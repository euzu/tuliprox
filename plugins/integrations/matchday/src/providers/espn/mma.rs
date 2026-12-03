//! Combat-sport card parsing: one fight card per event, one competition per bout.
//!
//! Every ESPN MMA promotion serves the same scoreboard shape. The distinct bout
//! start times give the card its segment times: three times are early prelims,
//! prelims and the main card, two are prelims and the main card, and any other
//! count is the main card alone. Bout order is not reliable across promotions, so the card's
//! own name picks the headline bout: the bout whose two fighters both appear in
//! it wins, and the last bout is the fallback.

use crate::{
    model::{Bout, Event, Team},
    providers::espn::{parse, PROVIDER},
    time,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet, HashSet};

/// Tokens too short or too common to identify a fighter in a card name.
const NAME_STOPWORDS: [&str; 6] = ["vs", "and", "the", "def", "jr", "sr"];

/// Every card of a scoreboard payload, in payload order.
///
/// A card that ESPN lists twice keeps one entry per id.
#[must_use]
pub fn events(payload: &Value, league: &str, sport: &str) -> Vec<Event> {
    let Some(list) = payload.get("events").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    list.iter().filter_map(|entry| event(entry, league, sport)).filter(|event| seen.insert(event.id.clone())).collect()
}

/// One fight card, or `None` when the payload lacks what a card needs.
#[must_use]
pub fn event(payload: &Value, league: &str, sport: &str) -> Option<Event> {
    let id = parse::non_empty(payload, "id")?;
    let competitions = payload.get("competitions")?.as_array()?;
    if competitions.is_empty() {
        return None;
    }

    let starts: BTreeSet<i64> = competitions
        .iter()
        .filter_map(|competition| parse::non_empty(competition, "date"))
        .filter_map(|date| time::rfc3339_unix(&date))
        .collect();
    let starts: Vec<i64> = starts.into_iter().collect();
    let first_start = *starts.first()?;
    // The provider groups a card's bouts by segment, so the count of distinct
    // bout times says how many segments the card has. A card whose bout times do
    // not group (each bout timed on its own) reads as one main card.
    let segment_codes: &[&str] = match starts.len() {
        2 => &["prelims", "main_card"],
        3 => &["early_prelims", "prelims", "main_card"],
        _ => &["main_card"],
    };
    let segment_starts =
        if segment_codes.len() == starts.len() { starts.as_slice() } else { std::slice::from_ref(&first_start) };
    let mut segment_times = BTreeMap::new();
    let mut time_segment: BTreeMap<i64, &str> = BTreeMap::new();
    for (start, code) in segment_starts.iter().zip(segment_codes) {
        segment_times.insert((*code).to_string(), *start);
        time_segment.insert(*start, code);
    }
    let main_card_start = segment_times.get("main_card").copied();

    let bouts: Vec<Bout> = competitions
        .iter()
        .enumerate()
        .filter_map(|(index, competition)| {
            let competitors = competition.get("competitors")?.as_array()?;
            if competitors.len() < 2 {
                return None;
            }
            let fighter1 = fighter_name(competitors.first()?)?;
            let fighter2 = fighter_name(competitors.get(1)?)?;
            let segment = parse::non_empty(competition, "date")
                .and_then(|date| time::rfc3339_unix(&date))
                .and_then(|start| time_segment.get(&start).copied())
                .unwrap_or("main_card");
            Some(Bout { fighter1, fighter2, segment: segment.to_string(), order: i64::try_from(index).ok()? })
        })
        .collect();

    let main_event = select_main_event(competitions, &parse::text(payload, "name"))?;
    let competitors = main_event.get("competitors")?.as_array()?;
    if competitors.len() < 2 {
        return None;
    }
    let fighter1 = fighter(competitors.first()?, league, sport);
    let fighter2 = fighter(competitors.get(1)?, league, sport);
    let short_name = format!("{} vs {}", fighter1.short_name, fighter2.short_name);

    let (fight_result_method, finish_round, finish_time) = fight_result(main_event);
    let (fighter1_scores, fighter2_scores) = judge_scores(main_event);
    let weight_class = main_event.get("type").and_then(|type_data| parse::non_empty(type_data, "abbreviation"));

    Some(Event {
        id,
        league: league.to_string(),
        sport: sport.to_string(),
        name: parse::text(payload, "name"),
        short_name,
        start_unix: first_start,
        home: fighter1,
        away: fighter2,
        status: parse::status(main_event.get("status").or_else(|| payload.get("status"))),
        venue: parse::venue(main_event.get("venue")).or_else(|| parse::venue(payload.get("venue"))),
        broadcasts: parse::broadcasts(main_event.get("broadcasts")),
        main_card_start,
        segment_times,
        bouts,
        fight_result_method,
        finish_round,
        finish_time,
        weight_class,
        fighter1_scores,
        fighter2_scores,
        ..Event::default()
    })
}

/// The headline bout: the first bout from the top whose two fighters both
/// appear in the card's name, else the last bout.
fn select_main_event<'a>(competitions: &'a [Value], event_name: &str) -> Option<&'a Value> {
    let event_tokens = name_tokens(event_name);
    if !event_tokens.is_empty() {
        for competition in competitions.iter().rev() {
            let Some(competitors) = competition.get("competitors").and_then(Value::as_array) else {
                continue;
            };
            if competitors.len() < 2 {
                continue;
            }
            let both_named = competitors.iter().take(2).all(|competitor| {
                let tokens = name_tokens(&fighter_name(competitor).unwrap_or_default());
                !tokens.is_disjoint(&event_tokens)
            });
            if both_named {
                return Some(competition);
            }
        }
    }
    competitions.last()
}

/// Accent-folded word tokens of a name, minus noise, for headline matching.
fn name_tokens(name: &str) -> BTreeSet<String> {
    deunicode::deunicode(name)
        .to_lowercase()
        .split(|character: char| !character.is_ascii_alphanumeric())
        .filter(|token| token.chars().count() >= 3 && !NAME_STOPWORDS.contains(token))
        .map(str::to_string)
        .collect()
}

/// The display name of the fighter in one competitor slot.
fn fighter_name(competitor: &Value) -> Option<String> {
    parse::non_empty(competitor.get("athlete").unwrap_or(competitor), "displayName")
}

/// A fighter as a team: the surname is the abbreviation and the record summary
/// rides along for the record variables.
fn fighter(competitor: &Value, league: &str, sport: &str) -> Team {
    let athlete = competitor.get("athlete").unwrap_or(competitor);
    let name = parse::text(athlete, "displayName");
    let short_name = parse::text(athlete, "shortName");
    let abbreviation = name.split_whitespace().last().map_or_else(|| short_name.clone(), str::to_string);
    Team {
        id: athlete.get("id").and_then(parse::id_text).unwrap_or_default(),
        provider: PROVIDER.to_string(),
        name,
        short_name,
        abbreviation,
        league: league.to_string(),
        sport: sport.to_string(),
        logo_url: headshot(athlete),
        record_summary: record_summary(competitor),
        ..Team::default()
    }
}

/// The fighter's headshot: full size first, then any smaller size the provider
/// has.
fn headshot(athlete: &Value) -> Option<String> {
    let headshots = athlete.get("headshots")?;
    ["full", "xlarge", "large", "medium"]
        .iter()
        .find_map(|size| headshots.get(*size).and_then(|data| parse::non_empty(data, "href")))
}

/// The fighter's overall record summary (`28-4-0`).
fn record_summary(competitor: &Value) -> Option<String> {
    let records = competitor.get("records")?.as_array()?;
    records
        .iter()
        .find(|record| parse::text(record, "type") == "total" || parse::text(record, "name") == "overall")
        .and_then(|record| parse::non_empty(record, "summary"))
}

/// The result method, finish round and finish time, for a finished bout only.
fn fight_result(competition: &Value) -> (Option<String>, Option<i64>, Option<String>) {
    let Some(status) = competition.get("status") else {
        return (None, None, None);
    };
    let state = status.get("type").and_then(|type_data| type_data.get("state")).and_then(Value::as_str);
    if state != Some("post") {
        return (None, None, None);
    }
    let finish_round = parse::number(status.get("period"));
    let finish_time = parse::non_empty(status, "displayClock");
    let method = competition.get("details").and_then(Value::as_array).and_then(|details| {
        details
            .iter()
            .filter_map(|detail| detail.get("type").map(|type_data| parse::text(type_data, "text")))
            .map(|text| text.to_ascii_lowercase())
            .find_map(|text| winner_method(&text))
    });
    (method.map(str::to_string), finish_round, finish_time)
}

/// The method a winner line names. The provider states the decision kind
/// (`Split Decision`, `Majority Decision`) and whether a knockout was technical,
/// so the line is read in full instead of collapsing every finish to one code.
fn winner_method(text: &str) -> Option<&'static str> {
    if !text.contains("winner") {
        return None;
    }
    if text.contains("decision") {
        return Some(if text.contains("split") {
            "decision_split"
        } else if text.contains("majority") {
            "decision_majority"
        } else {
            "decision_unanimous"
        });
    }
    if text.contains("tko") || text.contains("technical knockout") {
        return Some("tko");
    }
    if text.contains("ko") || text.contains("knockout") {
        return Some("ko");
    }
    if text.contains("submission") || text.contains("sub") {
        return Some("submission");
    }
    None
}

/// The judge score totals of each fighter, read from the top-level linescore
/// that ESPN nests per-round scores below.
fn judge_scores(competition: &Value) -> (Vec<i64>, Vec<i64>) {
    let mut fighter1_scores = Vec::new();
    let mut fighter2_scores = Vec::new();
    let Some(competitors) = competition.get("competitors").and_then(Value::as_array) else {
        return (fighter1_scores, fighter2_scores);
    };
    for competitor in competitors {
        let Some(total) = competitor.get("linescores").and_then(Value::as_array).and_then(|list| list.first()) else {
            continue;
        };
        let per_round = total.get("linescores").and_then(Value::as_array);
        if per_round.is_none_or(Vec::is_empty) {
            continue;
        }
        let Some(value) = parse::number(total.get("value")) else {
            continue;
        };
        match parse::number(competitor.get("order")) {
            Some(1) => fighter1_scores.push(value),
            Some(2) => fighter2_scores.push(value),
            _ => {}
        }
    }
    (fighter1_scores, fighter2_scores)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        matching::{
            detection::DetectionKeywords,
            matcher::{MatcherConfig, StreamMatchCache, StreamMatcher},
            result::MatchMethod,
        },
        model::{Broadcast, StatusState, Venue},
    };
    use chrono::NaiveDate;
    use chrono_tz::UTC;
    use serde_json::json;

    const SCOREBOARD_UFC: &str = include_str!("../../../tests/fixtures/espn_scoreboard_ufc.json");

    fn parsed(source: &str) -> Vec<Event> {
        let payload: Value = serde_json::from_str(source).expect("the fixture is json");
        events(&payload, "ufc", "mma")
    }

    #[test]
    fn a_card_carries_its_segments_bouts_and_headline_fight() {
        let cards = parsed(SCOREBOARD_UFC);
        assert_eq!(cards.len(), 1);
        let card = &cards[0];
        assert_eq!(card.id, "600049178");
        assert_eq!(card.league, "ufc");
        assert_eq!(card.sport, "mma");
        assert_eq!(card.name, "UFC 310: Pantoja vs. Asakura");
        assert_eq!(card.short_name, "A. Pantoja vs K. Asakura");
        assert_eq!(card.start_unix, 1_733_612_400, "2024-12-07T23:00Z");
        assert_eq!(
            card.segment_times,
            BTreeMap::from([
                ("early_prelims".to_string(), 1_733_612_400),
                ("prelims".to_string(), 1_733_619_600),
                ("main_card".to_string(), 1_733_626_800),
            ])
        );
        assert_eq!(card.main_card_start, Some(1_733_626_800));

        assert_eq!(card.bouts.len(), 3);
        assert_eq!(
            card.bouts[0],
            Bout {
                fighter1: "Cody Durden".to_string(),
                fighter2: "Joshua Van".to_string(),
                segment: "early_prelims".to_string(),
                order: 0
            }
        );
        assert_eq!(
            card.bouts[1],
            Bout {
                fighter1: "Dominick Reyes".to_string(),
                fighter2: "Anthony Smith".to_string(),
                segment: "prelims".to_string(),
                order: 1
            }
        );
        assert_eq!(
            card.bouts[2],
            Bout {
                fighter1: "Alexandre Pantoja".to_string(),
                fighter2: "Kai Asakura".to_string(),
                segment: "main_card".to_string(),
                order: 2
            }
        );

        assert_eq!(card.home.id, "3933168");
        assert_eq!(card.home.provider, "espn");
        assert_eq!(card.home.name, "Alexandre Pantoja");
        assert_eq!(card.home.short_name, "A. Pantoja");
        assert_eq!(card.home.abbreviation, "Pantoja");
        assert_eq!(card.home.record_summary.as_deref(), Some("29-5-0"));
        assert_eq!(
            card.home.logo_url.as_deref(),
            Some("https://a.espncdn.com/i/headshots/mma/players/full/3933168.png")
        );
        assert_eq!(card.away.id, "4691021");
        assert_eq!(card.away.name, "Kai Asakura");
        assert_eq!(card.away.abbreviation, "Asakura");
        assert_eq!(card.away.record_summary.as_deref(), Some("21-5-0"));
        assert_eq!(
            card.away.logo_url.as_deref(),
            Some("https://a.espncdn.com/i/headshots/mma/players/large/4691021.png")
        );
        assert_eq!(card.home.sport, "mma");
    }

    #[test]
    fn the_headline_fight_carries_its_result_and_weight_class() {
        let cards = parsed(SCOREBOARD_UFC);
        let card = &cards[0];
        assert_eq!(card.weight_class.as_deref(), Some("Flyweight"));
        assert_eq!(card.fight_result_method.as_deref(), Some("submission"));
        assert_eq!(card.finish_round, Some(2));
        assert_eq!(card.finish_time.as_deref(), Some("2:05"));
        assert_eq!(card.status.state, StatusState::Final);
        assert!(card.fighter1_scores.is_empty(), "the fixture carries no judge scorecard");
        assert!(card.fighter2_scores.is_empty());
        assert_eq!(
            card.venue,
            Some(Venue {
                name: "T-Mobile Arena".to_string(),
                city: Some("Las Vegas".to_string()),
                state: Some("NV".to_string()),
                country: Some("USA".to_string()),
            })
        );
        assert_eq!(
            card.broadcasts,
            [Broadcast { name: "ESPN+ PPV".to_string(), market: Some("national".to_string()) }]
        );
    }

    #[test]
    fn the_winner_line_names_the_finish_and_the_decision_kind() {
        for (detail, expected) in [
            ("Winner by Submission", Some("submission")),
            ("Winner by KO", Some("ko")),
            ("Winner by TKO", Some("tko")),
            ("Winner by Technical Knockout", Some("tko")),
            ("Winner by Decision", Some("decision_unanimous")),
            ("Winner by Unanimous Decision", Some("decision_unanimous")),
            ("Winner by Split Decision", Some("decision_split")),
            ("Winner by Majority Decision", Some("decision_majority")),
            ("Draw", None),
            ("", None),
        ] {
            assert_eq!(winner_method(&detail.to_ascii_lowercase()), expected, "{detail}");
        }
    }

    #[test]
    fn a_card_named_without_fighters_uses_the_last_bout() {
        let payload = json!({"events": [{
            "id": "600000001",
            "name": "PFL Dubai",
            "competitions": [
                {"date": "2026-02-07T17:00Z", "competitors": [
                    {"athlete": {"id": "1", "displayName": "First One"}},
                    {"athlete": {"id": "2", "displayName": "First Two"}}
                ]},
                {"date": "2026-02-07T17:00Z", "competitors": [
                    {"athlete": {"id": "3", "displayName": "Last One"}},
                    {"athlete": {"id": "4", "displayName": "Last Two"}}
                ]}
            ]
        }]});
        let cards = events(&payload, "pfl", "mma");
        assert_eq!(cards.len(), 1);
        assert_eq!(cards[0].home.name, "Last One");
        assert_eq!(cards[0].away.name, "Last Two");
        assert_eq!(cards[0].segment_times, BTreeMap::from([("main_card".to_string(), 1_770_483_600)]));
    }

    #[test]
    fn a_card_whose_bouts_are_individually_timed_reads_as_one_main_card() {
        let bout = |date: &str, first: &str, second: &str| {
            json!({"date": date, "competitors": [
                {"athlete": {"displayName": first}},
                {"athlete": {"displayName": second}}
            ]})
        };
        let payload = json!({"events": [{
            "id": "600000003",
            "name": "UFC Fight Night: Bautista vs Oliveira",
            "competitions": [
                bout("2026-03-14T22:00Z", "Opener One", "Opener Two"),
                bout("2026-03-14T23:00Z", "Middle One", "Middle Two"),
                bout("2026-03-15T00:00Z", "Co Main One", "Co Main Two"),
                bout("2026-03-15T01:00Z", "Mario Bautista", "Vinicius Oliveira"),
            ]
        }]});
        let cards = events(&payload, "ufc", "mma");
        assert_eq!(cards.len(), 1);
        let card = &cards[0];
        assert_eq!(card.segment_times, BTreeMap::from([("main_card".to_string(), 1_773_525_600)]));
        assert_eq!(card.start_unix, 1_773_525_600);
        assert_eq!(card.home.name, "Mario Bautista", "the card name picks the headline bout");
        assert_eq!(card.away.name, "Vinicius Oliveira");
        assert!(card.bouts.iter().all(|bout| bout.segment == "main_card"));
    }

    #[test]
    fn judge_scores_and_a_decision_are_read_from_linescores() {
        let payload = json!({"events": [{
            "id": "600000002",
            "name": "UFC 320: Smith vs Jones",
            "competitions": [{
                "date": "2026-06-14T22:00Z",
                "type": {"abbreviation": "Lightweight"},
                "status": {"period": 3, "displayClock": "5:00", "type": {"state": "post", "description": "Final"}},
                "details": [{"type": {"text": "Winner by Decision"}}],
                "competitors": [
                    {"order": 1, "athlete": {"id": "1", "displayName": "John Smith", "shortName": "J. Smith"},
                     "linescores": [{"value": 48, "linescores": [{"value": 10}]}]},
                    {"order": 2, "athlete": {"id": "2", "displayName": "Bob Jones", "shortName": "B. Jones"},
                     "linescores": [{"value": 47, "linescores": [{"value": 9}]}]}
                ]
            }]
        }]});
        let cards = events(&payload, "ufc", "mma");
        assert_eq!(cards.len(), 1);
        let card = &cards[0];
        assert_eq!(card.home.name, "John Smith");
        assert_eq!(card.fight_result_method.as_deref(), Some("decision_unanimous"));
        assert_eq!(card.fighter1_scores, vec![48]);
        assert_eq!(card.fighter2_scores, vec![47]);
    }

    #[test]
    fn a_card_without_bouts_or_a_date_yields_nothing() {
        assert!(events(&json!({}), "ufc", "mma").is_empty());
        assert!(events(&json!({"events": []}), "ufc", "mma").is_empty());
        assert!(events(&json!({"events": ["nope"]}), "ufc", "mma").is_empty());
        let payload = json!({"events": [
            {"id": "no-bouts", "name": "UFC 1", "competitions": []},
            {"id": "no-date", "name": "UFC 2", "competitions": [{"competitors": []}]},
            {"id": "one-side", "name": "UFC 3", "competitions": [{"date": "2026-06-14T22:00Z", "competitors": [
                {"athlete": {"displayName": "Only One"}}]}]}
        ]});
        assert!(events(&payload, "ufc", "mma").is_empty());
    }

    #[test]
    fn a_card_listed_twice_is_kept_once() {
        let payload: Value = serde_json::from_str(SCOREBOARD_UFC).expect("the fixture is json");
        let mut cards = payload["events"].as_array().expect("the fixture has events").clone();
        cards.push(cards[0].clone());
        assert_eq!(events(&json!({"events": cards}), "ufc", "mma").len(), 1);
    }

    #[test]
    fn a_name_token_set_drops_noise_and_short_tokens() {
        assert_eq!(
            name_tokens("UFC 310: Pantoja vs. Asakura"),
            BTreeSet::from(["310".to_string(), "asakura".to_string(), "pantoja".to_string(), "ufc".to_string()])
        );
        assert!(name_tokens("").is_empty());
    }

    #[test]
    fn a_parsed_card_reaches_the_event_card_matcher() {
        let cards = parsed(SCOREBOARD_UFC);
        let pool = BTreeMap::from([("ufc".to_string(), cards)]);
        let config =
            MatcherConfig { search_leagues: vec!["ufc".to_string()], user_tz: UTC, ..MatcherConfig::default() };
        let mut matcher =
            StreamMatcher::new(config, None, &[], DetectionKeywords::builtin(), pool, StreamMatchCache::new());
        let target = NaiveDate::from_ymd_opt(2024, 12, 7).expect("the card day is a valid date");
        let outcomes = matcher.match_stream(1, "UFC 310: Pantoja vs Asakura", target);
        assert_eq!(outcomes.len(), 1);
        assert!(outcomes[0].is_matched(), "{:?}", outcomes[0].failed_reason);
        assert_eq!(outcomes[0].event.as_ref().map(|event| event.id.as_str()), Some("600049178"));
        assert_eq!(outcomes[0].match_method, Some(MatchMethod::Keyword));
    }
}
