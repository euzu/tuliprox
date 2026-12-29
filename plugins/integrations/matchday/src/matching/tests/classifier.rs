//! Classifier tests: gender narrowing, abbreviation pairs, All-Star routing,
//! combat-sport promotions, language prefixes and team2 colon tails.

use crate::{
    matching::{
        classifier::{
            classify_stream, clean_team_name, detect_and_strip_feed_hint, detect_card_segment, detect_league_hint,
            detect_sport_hint, extract_event_card_hint, extract_feed_team_with_custom_regex,
            extract_teams_from_separator, find_game_separator, narrow_by_gender, ClassifyOptions, CustomRegexConfig,
            FeedSide, StreamCategory,
        },
        detection::{DetectionKeywords, UserKeyword, UserKeywords},
        tests::reference_day,
        Hint,
    },
    model::EventType,
};
use chrono::{Datelike, NaiveDate};

fn classify(name: &str) -> crate::matching::classifier::ClassifiedStream {
    classify_stream(name, &ClassifyOptions::new(reference_day()))
}

fn keywords() -> &'static DetectionKeywords { DetectionKeywords::builtin() }

fn many(values: &[&str]) -> Hint { Hint::Many(values.iter().map(|value| (*value).to_string()).collect()) }

fn hint_strings(hint: &Hint) -> Vec<String> { hint.iter().map(str::to_string).collect() }

#[test]
fn an_umbrella_league_hint_is_detected_as_a_list() {
    for (stream, expected) in [
        ("NCAAB: Duke vs UNC", vec!["mens-college-basketball", "womens-college-basketball"]),
        ("NCAAM: Duke vs UNC", vec!["mens-college-basketball"]),
        ("NCAAW: South Carolina vs LSU", vec!["womens-college-basketball"]),
    ] {
        let hint = detect_league_hint(stream, keywords()).expect(stream);
        assert_eq!(hint_strings(&hint), expected, "{stream}");
    }
}

#[test]
fn gender_markers_narrow_an_umbrella_hint() {
    let pair = many(&["mens-college-basketball", "womens-college-basketball"]);
    let efl = many(&["eng.2", "eng.3", "eng.4", "eng.fa"]);
    let cases: Vec<(Hint, &str, Hint)> = vec![
        (pair.clone(), "NCAAB 216: SOUTH CAROLINA @ LSU (W)", Hint::One("womens-college-basketball".to_string())),
        (pair.clone(), "NCAAB 100: Duke @ UNC (M)", Hint::One("mens-college-basketball".to_string())),
        (pair.clone(), "NCAAB 100: Duke @ UNC", pair.clone()),
        (pair.clone(), "NCAAB: Women: South Carolina @ LSU", Hint::One("womens-college-basketball".to_string())),
        (pair.clone(), "NCAAB 216: LSU (w)", Hint::One("womens-college-basketball".to_string())),
        (efl.clone(), "EFL: Portsmouth vs Southampton (W)", efl.clone()),
        (pair.clone(), "Fútbol Femenino: España vs Italia", Hint::One("womens-college-basketball".to_string())),
        (pair.clone(), "Liga Femenina", Hint::One("womens-college-basketball".to_string())),
        (pair.clone(), "Brasil Feminino", Hint::One("womens-college-basketball".to_string())),
        (pair.clone(), "España (F)", Hint::One("womens-college-basketball".to_string())),
        (pair.clone(), "Liga Masculina", Hint::One("mens-college-basketball".to_string())),
        (pair.clone(), "Feminine Hygiene Show", pair.clone()),
        (pair.clone(), "Menorca CF vs Ibiza", pair.clone()),
    ];
    for (leagues, text, expected) in cases {
        assert_eq!(narrow_by_gender(&leagues, text), expected, "{text}");
    }
}

#[test]
fn gender_markers_are_stripped_from_team_names() {
    for (name, expected) in [
        ("LSU (W)", "LSU"),
        ("Duke (M)", "Duke"),
        ("LSU (Women)", "LSU"),
        ("Duke (Men)", "Duke"),
        ("LSU (w)", "LSU"),
        ("España (F)", "España"),
        ("Boca (Femenino)", "Boca"),
        ("Madrid (Masculino)", "Madrid"),
    ] {
        assert_eq!(clean_team_name(name, false, keywords()), expected, "{name}");
    }
    assert!(!clean_team_name("Team (CBS)", false, keywords()).contains("CBS"));
}

#[test]
fn ncaab_streams_classify_with_a_narrowed_hint() {
    let result = classify("NCAAB 216: 3 SOUTH CAROLINA @ 6 LSU (W) | 2.14 8:30 PM | ABC");
    assert_eq!(result.league_hint, Some(Hint::One("womens-college-basketball".to_string())));
    assert!(!result.team1.unwrap_or_default().contains("(W)"));
    assert!(!result.team2.unwrap_or_default().contains("(W)"));

    let result = classify("NCAAB 100: Duke @ UNC (M) | 2.15 7:00 PM");
    assert_eq!(result.league_hint, Some(Hint::One("mens-college-basketball".to_string())));

    let result = classify("NCAAB: Duke @ UNC");
    assert_eq!(result.league_hint, Some(many(&["mens-college-basketball", "womens-college-basketball"])));
}

#[test]
fn bare_abbreviation_pairs_split_into_two_sides() {
    let cases = [
        ("TB vs DET", "TB", "DET"),
        ("MLB 05: TB vs DET", "TB", "DET"),
        ("TB @ DET", "TB", "DET"),
        ("TB at DET", "TB", "DET"),
        ("MLB: TB vs. DET @ 07:10 PM ET", "TB", "DET"),
        ("NY vs LA", "NY", "LA"),
        ("COL at SF", "COL", "SF"),
        ("SF vs Seattle Mariners", "SF", "Seattle Mariners"),
    ];
    for (stream, team1, team2) in cases {
        let result = classify(stream);
        assert_eq!(result.category, StreamCategory::TeamVsTeam, "{stream}");
        assert_eq!((result.team1.as_deref(), result.team2.as_deref()), (Some(team1), Some(team2)), "{stream}");
    }
}

#[test]
fn non_code_short_sides_are_rejected() {
    for side in ["F1", "12", "-:", "É1"] {
        let text = format!("{side} vs Detroit Tigers");
        let (separator, position) = find_game_separator(&text, keywords()).expect("separator");
        let (team1, team2) = extract_teams_from_separator(&text, &separator, position, keywords());
        assert_eq!(team1, None, "{side}");
        assert_eq!(team2.as_deref(), Some("Detroit Tigers"), "{side}");
    }
    let text = "A vs Detroit Tigers";
    let (separator, position) = find_game_separator(text, keywords()).expect("separator");
    assert_eq!(
        extract_teams_from_separator(text, &separator, position, keywords()),
        (None, Some("Detroit Tigers".to_string()))
    );
}

#[test]
fn full_names_are_unchanged() {
    let result = classify("Tampa Bay Rays vs Detroit Tigers");
    assert_eq!((result.team1.as_deref(), result.team2.as_deref()), (Some("Tampa Bay Rays"), Some("Detroit Tigers")));
}

#[test]
fn bracketed_league_tags_are_detected() {
    for (stream, expected) in [
        ("US (MLB) Seattle Mariners (S)", "mlb"),
        ("(NFL) Seattle Seahawks (P)", "nfl"),
        ("[NBA] Lakers vs Celtics", "nba"),
        ("(Apple) (MLS) 026 | Seattle vs. Austin", "usa.1"),
        ("{NHL} Bruins vs Rangers", "nhl"),
        ("NHL: Bruins vs Rangers", "nhl"),
        ("MLB: Brewers vs Dodgers", "mlb"),
    ] {
        assert_eq!(detect_league_hint(stream, keywords()), Some(Hint::One(expected.to_string())), "{stream}");
    }
    for stream in
        ["US (HD) Seattle Mariners", "US (4K) | Team A vs Team B", "(SD) Some Channel", "US Seattle Mariners (A)"]
    {
        assert_eq!(detect_league_hint(stream, keywords()), None, "{stream}");
    }
}

#[test]
fn a_bracketed_umbrella_hint_still_narrows_by_gender() {
    let result = classify("(NCAAB) (W): Duke vs UNC");
    assert_eq!(result.league_hint, Some(Hint::One("womens-college-basketball".to_string())));
}

#[test]
fn a_user_league_hint_runs_before_the_built_ins() {
    let user = UserKeywords { league_hints: vec![UserKeyword::regex(r"\(MLB\)", "llb")], ..UserKeywords::default() };
    let keywords = DetectionKeywords::with_user(&user);
    let options = ClassifyOptions::new(reference_day()).with_keywords(&keywords);
    let result = classify_stream("US (MLB) Little League Classic", &options);
    assert_eq!(result.league_hint, Some(Hint::One("llb".to_string())));
}

#[test]
fn little_league_streams_hint_llb_and_the_mlb_classic_stays_mlb() {
    for (stream, expected) in [
        (
            "US (ESPN+ 141) | Little League Baseball: Little League Baseball Regionals • MIL vs. LAD (2026-08-14 21:00:15)",
            "llb",
        ),
        ("Little League World Series: Japan vs Mexico", "llb"),
        ("LLWS Semifinal: Texas vs Florida", "llb"),
        ("LLB: Great Lakes vs Mountain", "llb"),
        ("MLB: Little League Classic • NYM vs SEA", "mlb"),
        ("MLB: Brewers vs Dodgers", "mlb"),
    ] {
        assert_eq!(detect_league_hint(stream, keywords()), Some(Hint::One(expected.to_string())), "{stream}");
    }
}

#[test]
fn the_womens_champions_league_outranks_the_mens_hint() {
    for (stream, expected) in [
        ("UEFA Women's Champions League Soccer | Real Madrid vs. Inter", "uefa.wchampions"),
        ("UEFA Women's Champions League Soccer | Juventus vs. OH Leuven", "uefa.wchampions"),
        ("Women's Champions League | Arsenal vs. Lyon", "uefa.wchampions"),
        ("Womens Champions League: Barcelona vs. Chelsea", "uefa.wchampions"),
        ("UWCL: Bayern Munich vs. PSG", "uefa.wchampions"),
        ("UEFA Champions League | Real Madrid vs. Inter", "uefa.champions"),
        ("Champions League: Arsenal vs. Bayern Munich", "uefa.champions"),
        ("UCL: Barcelona vs. PSG", "uefa.champions"),
    ] {
        assert_eq!(detect_league_hint(stream, keywords()), Some(Hint::One(expected.to_string())), "{stream}");
    }
    let result = classify("UEFA Women's Champions League Soccer | Real Madrid vs. Inter");
    assert_eq!(result.league_hint, Some(Hint::One("uefa.wchampions".to_string())));
    assert_eq!(result.team1.as_deref(), Some("Real Madrid"));
    assert_eq!(result.team2.as_deref(), Some("Inter"));
}

#[test]
fn frauen_bundesliga_streams_detect_ger_w_1_without_breaking_bundesliga() {
    for stream in [
        "DE: Frauen-Bundesliga: Bayern vs Wolfsburg",
        "Google Pixel Frauen-Bundesliga | Eintracht Frankfurt vs SGS Essen",
        "Frauen Bundesliga - Werder Bremen vs RB Leipzig",
        "Women's Bundesliga: Hoffenheim vs Leverkusen",
    ] {
        assert_eq!(detect_league_hint(stream, keywords()), Some(Hint::One("ger.w.1".to_string())), "{stream}");
    }
    assert_eq!(
        detect_league_hint("Bundesliga: Bayern vs Dortmund", keywords()),
        Some(Hint::Many(vec!["ger.1".to_string(), "ger.2".to_string()]))
    );
}

#[test]
fn rugby_names_the_sport_and_urc_hints_the_league() {
    let stream = "URC Rugby - Sharks @ Cardiff Blues";
    assert_eq!(detect_sport_hint(stream, keywords()), Some(Hint::One("Rugby".to_string())));
    assert_eq!(detect_league_hint(stream, keywords()), Some(Hint::One("urc".to_string())));
    for expected in [
        "Rugby: Leinster vs Munster",
        "NRL Rugby League: Sharks vs Storm",
        "Gallagher Premiership Rugby | Sale Sharks v Bath",
        "florugby: 2026 Toulon vs RC Vannes",
    ] {
        assert_eq!(detect_sport_hint(expected, keywords()), Some(Hint::One("Rugby".to_string())), "{expected}");
    }
    assert_eq!(
        detect_sport_hint("NHL: San Jose Sharks @ Vegas Golden Knights", keywords()),
        Some(Hint::One("Hockey".to_string()))
    );
    for (name, expected) in [
        ("URC: Glasgow Warriors v Edinburgh", "urc"),
        ("NRL: Cronulla Sharks vs Melbourne Storm", "nrl"),
        ("Super Rugby: Crusaders vs Blues", "super-rugby"),
    ] {
        assert_eq!(detect_league_hint(name, keywords()), Some(Hint::One(expected.to_string())), "{name}");
    }
    let result = classify(stream);
    assert_eq!(result.sport_hint, Some(Hint::One("Rugby".to_string())));
    assert_eq!(result.league_hint, Some(Hint::One("urc".to_string())));
    assert!(result.team1.unwrap_or_default().ends_with("Sharks"));
    assert_eq!(result.team2.as_deref(), Some("Cardiff Blues"));
}

#[test]
fn super_league_and_rfl_championship_detect_without_stealing_efl_championship() {
    for (stream, expected_league, expected_team1, expected_team2) in [
        (
            "Betfred Super League: Wigan Warriors v St Helens",
            Hint::One("super-league".to_string()),
            "Wigan Warriors",
            "St Helens",
        ),
        (
            "Rugby League Super League: Catalans Dragons v Toulouse Olympique",
            Hint::One("super-league".to_string()),
            "Catalans Dragons",
            "Toulouse Olympique",
        ),
        ("Super League | Leeds Rhinos vs Hull FC", Hint::One("super-league".to_string()), "Leeds Rhinos", "Hull FC"),
        (
            "Betfred Championship: Halifax Panthers v Barrow Raiders",
            Hint::One("rfl-championship".to_string()),
            "Halifax Panthers",
            "Barrow Raiders",
        ),
        (
            "RFL Championship: Featherstone Rovers v Bradford Bulls",
            Hint::One("rfl-championship".to_string()),
            "Featherstone Rovers",
            "Bradford Bulls",
        ),
        (
            "EFL Championship: Leeds United v Sunderland",
            many(&["eng.2", "eng.3", "eng.4", "eng.fa"]),
            "Leeds United",
            "Sunderland",
        ),
        ("Championship: Leeds v Hull City", Hint::One("eng.2".to_string()), "Leeds", "Hull City"),
    ] {
        assert_eq!(detect_league_hint(stream, keywords()), Some(expected_league.clone()), "{stream}");
        let classified = classify(stream);
        assert_eq!(classified.league_hint, Some(expected_league), "{stream}");
        assert_eq!(classified.team1.as_deref(), Some(expected_team1), "{stream}");
        assert_eq!(classified.team2.as_deref(), Some(expected_team2), "{stream}");
    }

    for (stream, expected) in [
        ("Betfred Championship: Halifax Panthers v Barrow Raiders", Some("rfl-championship")),
        ("Halifax Panthers v Barrow Raiders | RFL Championship", Some("rfl-championship")),
        ("Wigan Warriors v St Helens | Betfred Super League", Some("super-league")),
        ("Super League: Wigan v Saints", Some("super-league")),
        ("Super League - Wigan v Saints", Some("super-league")),
        ("UK | Super League: Wigan v Saints", Some("super-league")),
        ("UK: Super League - Wigan v Saints", Some("super-league")),
        ("(Super League: Wigan v Saints)", Some("super-league")),
        ("[Super League | Wigan v Saints]", Some("super-league")),
        ("(SL) Wigan v Saints", Some("super-league")),
        ("[SL] Wigan v Saints", Some("super-league")),
        ("Swiss Super League: Young Boys vs Basel", Some("sui.1")),
        ("Greek Super League: Olympiacos vs Panathinaikos", Some("gre.1")),
        ("Swiss | Super League: Young Boys vs Basel", None),
        ("Greek - Super League: Olympiacos v PAOK", None),
        ("Super League Greece: Olympiacos v PAOK", None),
        ("Chinese Super League: Shanghai Port v Shandong", None),
        ("Indian Super League: Mohun Bagan v Goa", None),
        ("Turkish Super League: Galatasaray v Fenerbahce", None),
        ("Uzbekistan Super League: Pakhtakor v Nasaf", None),
        ("Women's Super League: Arsenal vs Chelsea", None),
        ("SL: Wigan v Saints", None),
        ("SL | Wigan v Saints", None),
        ("SL - Wigan v Saints", None),
        ("SL| Rupavahini", None),
        ("SL: Sri Lanka v India", None),
        ("SL Benfica vs Sporting CP", None),
    ] {
        assert_eq!(
            detect_league_hint(stream, keywords()),
            expected.map(|code| Hint::One(code.to_string())),
            "{stream}"
        );
    }
}

#[test]
fn sport_hints_prefer_the_specific_vertical_and_the_specific_game() {
    for (text, expected) in [
        ("flofc: 2026 Catawba vs Tusculum - Men's", "Soccer"),
        ("flovolleyball: 2026 Maryville College vs Rhodes College - Women's", "Volleyball"),
        ("flohockey: 2026 Shawinigan Cataractes vs Rimouski Oceanic", "Hockey"),
        ("flofootball: 2026 Schreiner vs Centenary (LA)", "Football"),
        ("flohoops: 2026 Hofstra vs Towson", "Basketball"),
        ("florugby: 2026 Toulon vs RC Vannes", "Rugby"),
    ] {
        assert_eq!(detect_sport_hint(text, keywords()), Some(Hint::One(expected.to_string())), "{text}");
    }
    assert_eq!(
        detect_sport_hint("flofc: 2026 Football Club Dallas vs Hockey Town FC", keywords()),
        Some(Hint::One("Soccer".to_string()))
    );
    assert_eq!(detect_sport_hint("flolive: 2026 Central Michigan vs Davenport - Ultimate", keywords()), None);
    assert_eq!(detect_sport_hint("floracing: 2026 IMCA Creek Classic at 141 Speedway", keywords()), None);
}

#[test]
fn field_hockey_is_not_ice_hockey() {
    for name in [
        "(US) (BTN+ 010) | Field Hockey: Iowa at Michigan (2026-10-02 16:50:00)",
        "BIG10+ 02: Field Hockey La Salle at Rutgers Sun @ Sep 27 12:00PM ET",
        "Flo Sports 16: flolive: 2026 Dickinson vs Juniata - Field Hockey (Dickinson)",
    ] {
        assert_eq!(detect_sport_hint(name, keywords()), Some(Hint::One("Field Hockey".to_string())), "{name}");
    }
    for name in [
        "(US) (BTN+ 006) | Ice Hockey (W): Boston U at #1 Wisconsin (2026-10-01 19:50:00)",
        "Hockey: Bruins vs Rangers",
        "flohockey: 2026 Shawinigan Cataractes vs Rimouski Oceanic",
    ] {
        assert_eq!(detect_sport_hint(name, keywords()), Some(Hint::One("Hockey".to_string())), "{name}");
    }
}

#[test]
fn bare_football_is_ambiguous_and_qualified_football_is_not() {
    let hint = detect_sport_hint("English Football League: Arsenal vs Chelsea", keywords()).expect("sport");
    assert_eq!(hint_strings(&hint), vec!["Soccer", "Football"]);
    for text in [
        "NFL: Chiefs vs Bills",
        "American Football: Patriots vs Eagles",
        "College Football: Ohio State vs Michigan",
        "NCAAF: Alabama vs Auburn",
    ] {
        assert_eq!(detect_sport_hint(text, keywords()), Some(Hint::One("Football".to_string())), "{text}");
    }
    assert_eq!(detect_sport_hint("Soccer: LAFC vs Galaxy", keywords()), Some(Hint::One("Soccer".to_string())));
    assert_eq!(detect_sport_hint("Ice Hockey: Bruins vs Rangers", keywords()), Some(Hint::One("Hockey".to_string())));
    assert_eq!(
        detect_sport_hint("Basketball: Lakers vs Celtics", keywords()),
        Some(Hint::One("Basketball".to_string()))
    );
}

#[test]
fn generic_all_star_streams_route_to_the_all_star_category() {
    let result = classify("MLB All-Star Game");
    assert_eq!(result.category, StreamCategory::AllStar);
    assert_eq!(result.league_hint, Some(Hint::One("mlb".to_string())));
    let result = classify("MLS All-Star Game");
    assert_eq!(result.category, StreamCategory::AllStar);
    assert_eq!(result.league_hint, Some(Hint::One("usa.1".to_string())));
    assert_eq!(classify("MLS All-Stars vs Liga MX All-Stars").category, StreamCategory::AllStar);
    assert_eq!(classify("American All-Stars vs National All-Stars").category, StreamCategory::TeamVsTeam);
    assert_eq!(classify("Yankees vs Red Sox").category, StreamCategory::TeamVsTeam);
}

#[test]
fn combat_sport_promotions_classify_like_ufc() {
    for (stream, league) in [
        ("PFL Dubai: Nurmagomedov vs. Davis", "pfl"),
        ("PFL 5: Main Card", "pfl"),
        ("US: PFL Chicago (Prelims)", "pfl"),
        ("Professional Fighters League - Prelims", "pfl"),
        ("LFA 235: Stewart vs. Havener", "lfa"),
        ("Legacy Fighting Alliance 230", "lfa"),
        ("UFC 335: Prelims", "ufc"),
    ] {
        assert_eq!(detect_league_hint(stream, keywords()), Some(Hint::One(league.to_string())), "{stream}");
    }
    let result = classify("PFL Dubai: Nurmagomedov vs. Davis");
    assert_eq!(result.category, StreamCategory::EventCard);
    assert_eq!(result.league_hint, Some(Hint::One("pfl".to_string())));
    assert_eq!(result.team1.as_deref(), Some("Nurmagomedov"));
    assert_eq!(result.team2.as_deref(), Some("Davis"));

    assert_eq!(extract_event_card_hint("LFA 235: Stewart vs. Havener").as_deref(), Some("LFA 235"));
    assert_eq!(extract_event_card_hint("PFL 5: Main Card").as_deref(), Some("PFL 5"));
    assert_eq!(detect_card_segment("PFL 5: Main Card", keywords()).as_deref(), Some("main_card"));
    assert_eq!(detect_card_segment("PFL Chicago: Pettis vs. McKee (Prelims)", keywords()).as_deref(), Some("prelims"));
}

#[test]
fn the_en_espanol_language_marker_is_not_part_of_the_team() {
    let result = classify("ESPN+ 20: En Español-Burgos vs. Eldense @ Sep 27 12:20PM ET");
    assert_eq!((result.team1.as_deref(), result.team2.as_deref()), (Some("Burgos"), Some("Eldense")));
    assert_eq!(classify("En Español: Navy vs. UAB").team1.as_deref(), Some("Navy"));
    assert_eq!(classify("ESPN+ 02: En Espanol - Valladolid vs. Cordoba").team1.as_deref(), Some("Valladolid"));
    assert_eq!(classify("Peacock 04: USA vs. Chile (Español) @ 29 Sep 07:30 PM ET").team1.as_deref(), Some("USA"));
}

#[test]
fn a_camera_tag_does_not_steal_the_date() {
    let result = classify("AHL 01 | 2026 CHICAGO WOLVES VS TORONTO MARLIES CAM 01 NOV 21 01:30PM ET");
    assert_eq!(result.normalized.extracted_date, Some(NaiveDate::from_ymd_opt(2026, 11, 21).expect("valid date")));
    assert_eq!(result.team2.as_deref(), Some("TORONTO MARLIES"));

    let result = classify("CHICAGO WOLVES VS TORONTO MARLIES 21 Nov 26 7:30PM ET");
    let extracted = result.normalized.extracted_date.expect("date");
    assert_eq!((extracted.month(), extracted.day()), (11, 21));
}

#[test]
fn a_team2_colon_tail_is_truncated_not_treated_as_a_prefix() {
    let cases = [
        ("Bills vs 142: Broncos", "Bills", "Broncos"),
        ("Bills vs ESPN+ 45: Broncos", "Bills", "Broncos"),
        ("Bills vs ESPN+ 45: Broncos: 12:00 PM ET", "Bills", "Broncos"),
        ("Bills vs ESPN: Broncos", "Bills", "Broncos"),
        ("Bills vs NFL RedZone: Broncos", "Bills", "Broncos"),
        ("Bills vs DAZN 03: Broncos", "Bills", "Broncos"),
        ("Bills vs DAZN 03: ESPN: Broncos: NFL RedZone", "Bills", "Broncos"),
        ("Bills vs Broncos: ESPN", "Bills", "Broncos"),
        ("Bills vs Broncos (:05)", "Bills", "Broncos"),
        ("Dortmund vs Schalke 04: 12:00 PM ET", "Dortmund", "Schalke 04"),
        (
            "LIVE: BRIDGEWATER STATE VS. AMHERST (FIRST ROUND): Sat 21 Nov 12:00 EST (US):  : USA: ESPN+ [PPV EVENTS] 36 [1080p]",
            "BRIDGEWATER STATE",
            "AMHERST",
        ),
        (
            "End: Italia: Brescia Lions vs. Napoli Knights: all: 21-11-2026: 12:00 (GMT):  : USA: SOCCER [PPV EVENTS] 55 [1080p]",
            "Brescia Lions",
            "Napoli Knights",
        ),
    ];
    for (stream, team1, team2) in cases {
        let result = classify(stream);
        assert_eq!((result.team1.as_deref(), result.team2.as_deref()), (Some(team1), Some(team2)), "{stream}");
    }
}

#[test]
fn a_custom_fighters_regex_drives_an_event_card() {
    let config = CustomRegexConfig::default().with_fighters(r"(?P<fighter1>SUPERMAN)\s+VS\s+(?P<fighter2>BATMAN)");
    let options =
        ClassifyOptions::new(reference_day()).with_event_type(EventType::EventCard).with_custom_regex(&config);
    let result = classify_stream("UFC 300 | SUPERMAN VS BATMAN", &options);
    assert_eq!(result.category, StreamCategory::EventCard);
    assert_eq!(result.team1.as_deref(), Some("SUPERMAN"));
    assert_eq!(result.team2.as_deref(), Some("BATMAN"));
    assert!(result.custom_regex_used);
}

#[test]
fn non_ascii_names_split_at_their_separator() {
    let result = classify("Espanha vs França");
    assert_eq!((result.team1.as_deref(), result.team2.as_deref()), (Some("Espanha"), Some("Franca")));
    let result = classify("İstanbul Başakşehir vs Galatasaray");
    assert_eq!((result.team1.as_deref(), result.team2.as_deref()), (Some("Istanbul Basaksehir"), Some("Galatasaray")));
    let result = classify("Malmö FF at AIK @ Sep 27 3:00 PM");
    assert_eq!((result.team1.as_deref(), result.team2.as_deref()), (Some("Malmo FF"), Some("AIK")));
}

#[test]
fn a_date_and_clock_tail_is_placeholder_material_not_a_matchup() {
    let result = classify("Court 8 @ 2026-09-10 10:00AM ET");
    assert_eq!(result.category, StreamCategory::Placeholder);
}

#[test]
fn a_masked_iso_date_never_reaches_a_team_side() {
    let result = classify("(US) (BTN+ 010) | Field Hockey: Iowa at Michigan (2026-10-02 16:50:00)");
    assert_eq!(result.category, StreamCategory::TeamVsTeam, "{:?}", result.team1);
    assert_eq!(result.team2.as_deref(), Some("Michigan"));
}

#[test]
fn feed_badges_are_detected_and_stripped() {
    let positives: [(&str, FeedSide, &str); 16] = [
        ("NHL 01: Bruins @ Rangers (Home)", FeedSide::Home, "NHL 01: Bruins @ Rangers"),
        ("MLB | Yankees vs Red Sox - Away Feed", FeedSide::Away, "MLB | Yankees vs Red Sox"),
        ("NBA: Lakers at Celtics [AWAY]", FeedSide::Away, "NBA: Lakers at Celtics"),
        ("Home Feed: NYY @ BOS 7:05 PM", FeedSide::Home, "NYY @ BOS 7:05 PM"),
        ("Bruins @ Rangers - Home", FeedSide::Home, "Bruins @ Rangers"),
        ("Away | Lakers at Celtics", FeedSide::Away, "Lakers at Celtics"),
        ("Yankees vs Red Sox (Away Broadcast)", FeedSide::Away, "Yankees vs Red Sox"),
        ("BOS @ NYY Visitor Feed", FeedSide::Away, "BOS @ NYY"),
        ("Lakers at Celtics - Road Commentary", FeedSide::Away, "Lakers at Celtics"),
        ("Home Team Feed: Bruins @ Rangers", FeedSide::Home, "Bruins @ Rangers"),
        ("Rangers vs Bruins [Home Stream]", FeedSide::Home, "Rangers vs Bruins"),
        ("Visiting Team Feed - Yankees vs Red Sox", FeedSide::Away, "Yankees vs Red Sox"),
        ("NBA: Lakers at Celtics (Visitor Call)", FeedSide::Away, "NBA: Lakers at Celtics"),
        ("Home Call: Lakers at Celtics", FeedSide::Home, "Lakers at Celtics"),
        ("Yankees vs Red Sox - away-feed", FeedSide::Away, "Yankees vs Red Sox"),
        ("US (Peacock 057): Home Feed: NYY", FeedSide::Home, "US (Peacock 057): NYY"),
    ];
    for (name, side, cleaned) in positives {
        assert_eq!(detect_and_strip_feed_hint(name, &[], &[]), (cleaned.to_string(), Some(side)), "{name}");
    }

    let negatives = [
        "Home Run Derby",
        "Home Nations Championship",
        "Away Days",
        "The Home Team Show",
        "Road Trip Rally",
        "Visiting Scholars Panel",
        "Bruins vs Rangers",
        "Homefield Advantage",
        "Away Goals Rule Book",
        "Visiting Team Doctors",
        "Streams: Home Improvement Hour",
        "Home",
    ];
    for name in negatives {
        assert_eq!(detect_and_strip_feed_hint(name, &[], &[]), (name.to_string(), None), "{name}");
    }
}

#[test]
fn classify_strips_the_badge_before_the_teams_are_parsed() {
    let result = classify("Detroit Lions at Kansas City Chiefs (Away)");
    assert_eq!(result.feed_hint, Some(FeedSide::Away));
    assert_eq!(result.team2.as_deref(), Some("Kansas City Chiefs"));
}

#[test]
fn custom_feed_terms_are_matched_before_the_built_in_patterns() {
    let home = vec!["Home Dugout".to_string()];
    assert_eq!(
        detect_and_strip_feed_hint("Yankees vs Red Sox [Home Dugout]", &home, &[]),
        ("Yankees vs Red Sox".to_string(), Some(FeedSide::Home))
    );
    let away = vec!["Premium".to_string()];
    assert_eq!(
        detect_and_strip_feed_hint("Game Premium Feed", &[], &away),
        ("Game Feed".to_string(), Some(FeedSide::Away))
    );
    let options = ClassifyOptions::new(reference_day()).with_feed_terms(&home, &away);
    let result = classify_stream("Yankees vs Red Sox Home Dugout", &options);
    assert_eq!(result.feed_hint, Some(FeedSide::Home));
}

#[test]
fn a_badge_between_double_separators_keeps_the_channel_delimiter() {
    assert_eq!(
        detect_and_strip_feed_hint("Yankees vs Red Sox // Home Feed // DAZN", &[], &[]),
        ("Yankees vs Red Sox // DAZN".to_string(), Some(FeedSide::Home))
    );
    let result = classify("Yankees vs Red Sox // Home Feed // DAZN");
    assert_eq!(result.team2.as_deref(), Some("Red Sox"), "the channel stays out of the team name");
}

#[test]
fn accented_feed_terms_match_the_normalized_text() {
    let home = vec!["Équipe à domicile".to_string()];
    let options = ClassifyOptions::new(reference_day()).with_feed_terms(&home, &[]);
    let result = classify_stream("Yankees vs Red Sox Équipe à domicile", &options);
    assert_eq!(result.feed_hint, Some(FeedSide::Home));
    assert_eq!(result.team2.as_deref(), Some("Red Sox"));
}

#[test]
fn custom_feed_team_captures_named_positional_and_js_groups() {
    for pattern in
        [r"\((?P<feed_team>[A-Za-z]+) In-Arena\)", r"\(([A-Za-z]+) In-Arena\)", r"\((?<feed_team>[A-Za-z]+) In-Arena\)"]
    {
        let config = CustomRegexConfig::default().with_feed_team(pattern);
        assert!(config.feed_team_enabled());
        assert_eq!(config.feed_team_source(), Some(pattern));
        assert_eq!(
            extract_feed_team_with_custom_regex("Rockets vs Thunder (Rockets In-Arena)", &config).as_deref(),
            Some("Rockets"),
            "{pattern}"
        );
        let options = ClassifyOptions::new(reference_day()).with_custom_regex(&config);
        let result = classify_stream("Rockets vs Thunder (Rockets In-Arena)", &options);
        assert_eq!(result.feed_team_hint.as_deref(), Some("Rockets"), "{pattern}");
        assert_eq!(result.feed_hint, None);
    }
}

#[test]
fn custom_feed_team_strips_the_mark_and_yields_to_a_badge() {
    let config = CustomRegexConfig::default().with_feed_team(r"\((?P<feed_team>[A-Za-z]+) In-Arena\)");
    let options = ClassifyOptions::new(reference_day()).with_custom_regex(&config);
    let result = classify_stream("Rockets vs Thunder (Thunder In-Arena)", &options);
    assert_eq!(result.team2.as_deref(), Some("Thunder"));
    assert!(!result.feed_text.contains("In-Arena"), "{}", result.feed_text);

    // A built-in badge wins: the custom pattern is not consulted.
    let result = classify_stream("Rockets vs Thunder (Home) (Rockets In-Arena)", &options);
    assert_eq!(result.feed_hint, Some(FeedSide::Home));
    assert_eq!(result.feed_team_hint, None);

    // A configured term wins the same way.
    let home = vec!["HomeOf".to_string()];
    let options = ClassifyOptions::new(reference_day()).with_custom_regex(&config).with_feed_terms(&home, &[]);
    let result = classify_stream("Rockets vs Thunder (HomeOf) (Rockets In-Arena)", &options);
    assert_eq!(result.feed_hint, Some(FeedSide::Home));
    assert_eq!(result.feed_team_hint, None);
}

#[test]
fn custom_feed_team_surrounding_context_pattern_keeps_the_matchup() {
    for pattern in [
        r"^NBA League Pass \d+:\s*.+\s+vs\s+.+\s+\((?P<feed_team>[A-Za-z]+)\s+In-Arena\)",
        r"Thunder\s*\((?P<feed_team>[A-Za-z]+)\s+In-Arena\)",
    ] {
        let config = CustomRegexConfig::default().with_feed_team(pattern);
        let options = ClassifyOptions::new(reference_day()).with_custom_regex(&config);
        let stream = if pattern.starts_with('^') {
            "NBA League Pass 01: Rockets vs Thunder (Rockets In-Arena)"
        } else {
            "Rockets vs Thunder (Rockets In-Arena)"
        };
        let result = classify_stream(stream, &options);
        assert_eq!(result.category, StreamCategory::TeamVsTeam, "{pattern}: {result:?}");
        assert_eq!(result.team1.as_deref(), Some("Rockets"), "{pattern}");
        assert!(result.team2.as_deref().is_some_and(|team| team.starts_with("Thunder")), "{pattern}: {result:?}");
        assert_eq!(result.feed_team_hint.as_deref(), Some("Rockets"), "{pattern}");
    }

    let config = CustomRegexConfig::default().with_feed_team(r"\((?P<feed_team>[A-Za-z]+) In-Arena\)");
    let options = ClassifyOptions::new(reference_day()).with_custom_regex(&config);
    let result = classify_stream("Rockets vs Thunder (Thunder In-Arena)", &options);
    assert_eq!(result.category, StreamCategory::TeamVsTeam);
    assert_eq!(result.feed_team_hint.as_deref(), Some("Thunder"));
    assert!(!result.feed_text.contains("(Thunder In-Arena)"), "{}", result.feed_text);
    assert!(!result.feed_text.contains("In-Arena"), "{}", result.feed_text);
}

#[test]
fn custom_feed_team_pattern_that_deletes_the_first_matchup_keeps_the_original_matchup() {
    let config = CustomRegexConfig::default().with_feed_team(r"^(?P<feed_team>Rockets) vs Thunder\s*/");
    let options = ClassifyOptions::new(reference_day()).with_custom_regex(&config);
    let result = classify_stream("Rockets vs Thunder / Lakers vs Celtics", &options);
    assert_eq!(result.category, StreamCategory::TeamVsTeam);
    assert_eq!(result.team1.as_deref(), Some("Rockets"));
    assert!(
        result.team2.as_deref().is_some_and(|team| team.starts_with("Thunder")),
        "team2 must start with Thunder, got {:?}",
        result.team2
    );
    assert_eq!(result.feed_team_hint.as_deref(), Some("Rockets"));
}

#[test]
fn custom_feed_team_falls_back_to_the_stream_name() {
    // The pattern references date text the normalized text masks out.
    let config = CustomRegexConfig::default().with_feed_team(r"(?P<feed_team>Rockets) vs Thunder @ 27 Dec");
    let options = ClassifyOptions::new(reference_day()).with_custom_regex(&config);
    let result = classify_stream("Rockets vs Thunder @ 27 Dec 03:30 PM ET", &options);
    assert_eq!(result.feed_team_hint.as_deref(), Some("Rockets"));
    assert_eq!(result.team1.as_deref(), Some("Rockets"));
}
