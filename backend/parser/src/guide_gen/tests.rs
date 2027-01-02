use super::*;
use crate::ics::fill_dummy_gaps;
use chrono::{TimeZone, Utc};
use chrono_tz::{America, Europe, Tz};
use regex::Regex;
use shared::model::EpgNameFieldDto;
use std::collections::HashMap;

const EVENT: &str = r"^(?<title>.+?) (?<start>\d{1,2}:\d{2})(?: (?<tz>\S+))?$";

fn utc(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> i64 {
    Utc.with_ymd_and_hms(year, month, day, hour, minute, 0).single().expect("valid time").timestamp()
}

fn window(timezone: Tz, now: i64, days_past: u16, days_future: u16) -> GuideWindow {
    GuideWindow { timezone, days_past, days_future, now }
}

fn event_strategy(pattern: &str) -> NamePatternStrategy {
    NamePatternStrategy {
        field: EpgNameFieldDto::Caption,
        pattern: Regex::new(pattern).expect("pattern"),
        time_format: "%H:%M".to_string(),
        date_format: None,
        timezone: Tz::UTC,
        tz_aliases: HashMap::new(),
        duration_minutes: 180,
        title: "{title}".to_string(),
        description: None,
        upcoming_title: None,
        ended_title: None,
        filler_block_hours: 4,
    }
}

fn pattern_strategy(strategy: NamePatternStrategy) -> GuideStrategy { GuideStrategy::NamePattern(Box::new(strategy)) }

fn blocks_strategy(pattern: Option<&str>, title: &str, block_hours: u8) -> GuideStrategy {
    GuideStrategy::ChannelName(ChannelNameStrategy {
        field: EpgNameFieldDto::Caption,
        pattern: pattern.map(|pattern| Regex::new(pattern).expect("pattern")),
        title: title.to_string(),
        description: None,
        block_hours,
    })
}

/// Start, stop and title of the event of `name` seen at `now`.
fn event(strategy: NamePatternStrategy, name: &str, now: i64) -> Result<(i64, i64, String), CaptureMiss> {
    let window = window(Tz::UTC, now, 7, 14);
    match capture(name, &pattern_strategy(strategy), &window)? {
        GuidePlan::Event { start, stop, title, .. } => Ok((start, stop, title.to_string())),
        plan => panic!("expected an event, got {plan:?}"),
    }
}

fn starts(strategy: NamePatternStrategy, name: &str, now: i64) -> Result<i64, CaptureMiss> {
    event(strategy, name, now).map(|(start, _, _)| start)
}

fn rows(programmes: &[EpgProgramme]) -> Vec<(i64, i64, &str)> {
    programmes.iter().map(|p| (p.start, p.stop, p.title.as_deref().unwrap_or_default())).collect()
}

fn expanded(plan: &GuidePlan, window: &GuideWindow, real: &[EpgProgramme]) -> Vec<EpgProgramme> {
    expand(&"tp-gen.test".intern(), plan, window, real).expect("expand")
}

#[test]
fn groups_give_title_start_and_duration() {
    let now = utc(2027, 1, 2, 12, 0);

    assert_eq!(
        event(event_strategy(EVENT), "  NFL: Bills vs Jets 20:00 ", now),
        Ok((utc(2027, 1, 2, 20, 0), utc(2027, 1, 2, 23, 0), "NFL: Bills vs Jets".to_string()))
    );
    assert_eq!(starts(event_strategy(EVENT), "no time here", now), Err(CaptureMiss::Pattern));
    assert_eq!(starts(event_strategy(EVENT), "   ", now), Err(CaptureMiss::Pattern));
    assert_eq!(starts(event_strategy(EVENT), "Match 25:99", now), Err(CaptureMiss::Time));
}

#[test]
fn an_hour_without_minutes_is_a_full_hour() {
    let mut strategy = event_strategy(r"(?<title>.+) (?<start>\d{1,2}(?:AM|PM))$");
    strategy.time_format = "%I%p".to_string();
    let now = utc(2027, 1, 2, 12, 0);

    assert_eq!(starts(strategy.clone(), "Fight 8PM", now), Ok(utc(2027, 1, 2, 20, 0)));
    assert_eq!(starts(strategy, "Fight 13PM", now), Err(CaptureMiss::Time));
}

#[test]
fn the_name_group_of_time_and_name_fill_the_templates() {
    let mut strategy = event_strategy(r"^(?<slot>\w+) (?<league>\w+) (?<start>\d{1,2}:\d{2})$");
    strategy.title = "{league} at {time}".to_string();
    strategy.description = Some("{slot}: {name} {".to_string());
    strategy.upcoming_title = Some("Upcoming: {league} at {time}".to_string());
    strategy.ended_title = Some("Ended: {league}".to_string());
    let window = window(America::New_York, utc(2027, 1, 2, 12, 0), 0, 0);
    strategy.timezone = America::New_York;

    let plan = capture("PPV01 NBA 19:30", &pattern_strategy(strategy), &window).expect("event");

    let GuidePlan::Event { title, desc, upcoming, ended, block_hours, .. } = plan else { panic!("event") };
    assert_eq!(title.as_ref(), "NBA at 19:30");
    assert_eq!(desc.as_deref(), Some("PPV01: PPV01 NBA 19:30 {"));
    assert_eq!(upcoming.as_deref(), Some("Upcoming: NBA at 19:30"));
    assert_eq!(ended.as_deref(), Some("Ended: NBA"));
    assert_eq!(block_hours, 4);
}

#[test]
fn the_timezone_of_the_name_wins_over_the_strategy() {
    let now = utc(2027, 1, 2, 12, 0);
    let mut strategy = event_strategy(EVENT);
    strategy.timezone = Europe::Berlin;

    assert_eq!(starts(strategy.clone(), "Game 20:00", now), Ok(utc(2027, 1, 2, 19, 0)));
    for zone in ["ET", "est", "EDT", "America/New_York"] {
        assert_eq!(starts(strategy.clone(), &format!("Game 20:00 {zone}"), now), Ok(utc(2027, 1, 3, 1, 0)), "{zone}");
    }
    assert_eq!(starts(strategy.clone(), "Game 20:00 UK", now), Ok(utc(2027, 1, 2, 20, 0)));
    assert_eq!(starts(strategy.clone(), "Game 20:00 PST", now), Ok(utc(2027, 1, 3, 4, 0)));
    assert_eq!(starts(strategy.clone(), "Game 20:00 XYZ", now), Err(CaptureMiss::Time));

    strategy.tz_aliases = HashMap::from([("ET".to_string(), Europe::Athens), ("XYZ".to_string(), Tz::UTC)]);
    assert_eq!(starts(strategy.clone(), "Game 20:00 ET", now), Ok(utc(2027, 1, 2, 18, 0)));
    assert_eq!(starts(strategy, "Game 20:00 xyz", now), Ok(utc(2027, 1, 2, 20, 0)));
}

#[test]
fn a_name_without_a_date_is_the_occurrence_around_now() {
    let strategy = || event_strategy(EVENT);
    let late = utc(2027, 1, 2, 23, 30);

    assert_eq!(starts(strategy(), "Game 20:00", late), Ok(utc(2027, 1, 2, 20, 0)), "ended today");
    assert_eq!(starts(strategy(), "Game 00:30", late), Ok(utc(2027, 1, 3, 0, 30)), "tomorrow");
    assert_eq!(starts(strategy(), "Game 23:00", utc(2027, 1, 2, 0, 30)), Ok(utc(2027, 1, 1, 23, 0)), "running");
    assert_eq!(starts(strategy(), "Game 20:00", utc(2027, 1, 2, 6, 0)), Ok(utc(2027, 1, 2, 20, 0)), "later today");
    // Six hours back is still today, a minute more is tomorrow.
    assert_eq!(starts(strategy(), "Game 17:30", late), Ok(utc(2027, 1, 2, 17, 30)));
    assert_eq!(starts(strategy(), "Game 17:29", late), Ok(utc(2027, 1, 3, 17, 29)));
}

#[test]
fn a_long_duration_extends_the_lookback_up_to_23_hours() {
    let now = utc(2027, 1, 2, 23, 30);
    let mut strategy = event_strategy(EVENT);
    strategy.duration_minutes = 600;

    assert_eq!(starts(strategy.clone(), "Game 13:30", now), Ok(utc(2027, 1, 2, 13, 30)));
    assert_eq!(starts(strategy.clone(), "Game 13:29", now), Ok(utc(2027, 1, 3, 13, 29)));
    strategy.duration_minutes = 1440;
    assert_eq!(starts(strategy.clone(), "Game 00:30", now), Ok(utc(2027, 1, 2, 0, 30)));
    assert_eq!(starts(strategy, "Game 00:29", now), Ok(utc(2027, 1, 3, 0, 29)));
}

#[test]
fn a_date_without_year_is_the_closest_one() {
    let mut strategy = event_strategy(r"(?<title>.+) (?<date>\d{1,2}/\d{1,2}) (?<start>\d{1,2}:\d{2})");
    strategy.date_format = Some("%m/%d".to_string());

    assert_eq!(starts(strategy.clone(), "Game 1/1 20:00", utc(2026, 12, 31, 12, 0)), Ok(utc(2027, 1, 1, 20, 0)));
    assert_eq!(starts(strategy.clone(), "Game 12/31 20:00", utc(2027, 1, 1, 12, 0)), Ok(utc(2026, 12, 31, 20, 0)));
    assert_eq!(starts(strategy.clone(), "Game 2/31 20:00", utc(2027, 1, 2, 12, 0)), Err(CaptureMiss::Time));
    assert_eq!(starts(strategy.clone(), "Game 13/1 20:00", utc(2027, 1, 2, 12, 0)), Err(CaptureMiss::Time));
    // 29 February exists in one of the three years only.
    strategy.upcoming_title = Some("Soon".to_string());
    assert_eq!(starts(strategy, "Game 2/29 20:00", utc(2027, 12, 30, 12, 0)), Ok(utc(2028, 2, 29, 20, 0)));
}

#[test]
fn a_date_with_year_is_taken_as_written_and_an_empty_one_as_missing() {
    let mut strategy = event_strategy(r"(?<title>.+?) (?<date>[\d.]*) ?(?<start>\d{1,2}:\d{2})$");
    strategy.date_format = Some("%d.%m.%y".to_string());
    let now = utc(2027, 1, 2, 12, 0);

    assert_eq!(starts(strategy.clone(), "Game 05.01.27 20:00", now), Ok(utc(2027, 1, 5, 20, 0)));
    assert_eq!(starts(strategy.clone(), "Game  20:00", now), Ok(utc(2027, 1, 2, 20, 0)));
    // Far outside the window and no filler.
    assert_eq!(starts(strategy, "Game 05.01.20 20:00", now), Err(CaptureMiss::Window));
}

#[test]
fn an_end_not_after_the_start_is_on_the_next_day() {
    let strategy = || event_strategy(r"(?<title>.+) (?<start>\d{1,2}:\d{2})-(?<end>\d{1,2}:\d{2})");
    let now = utc(2027, 1, 2, 12, 0);
    let stops = |name: &str| event(strategy(), name, now).map(|(_, stop, _)| stop);

    assert_eq!(stops("Game 20:00-22:15"), Ok(utc(2027, 1, 2, 22, 15)));
    assert_eq!(stops("Game 20:00-01:00"), Ok(utc(2027, 1, 3, 1, 0)));
    // A 24 hour event that started yesterday at 20:00 is still running at noon.
    assert_eq!(stops("Game 20:00-20:00"), Ok(utc(2027, 1, 2, 20, 0)));
    assert_eq!(stops("Game 20:00-31:00"), Err(CaptureMiss::Time));
}

#[test]
fn clock_changes_move_to_a_real_instant() {
    let mut strategy = event_strategy(EVENT);
    strategy.timezone = America::New_York;

    // 02:30 is skipped on 14 March 2027, the next real minute is 03:00 EDT.
    assert_eq!(starts(strategy.clone(), "Game 02:30", utc(2027, 3, 14, 5, 0)), Ok(utc(2027, 3, 14, 7, 0)));
    // 01:30 happens twice on 7 November 2027, the first one counts.
    assert_eq!(starts(strategy, "Game 01:30", utc(2027, 11, 7, 4, 0)), Ok(utc(2027, 11, 7, 5, 30)));
}

#[test]
fn blocks_cover_every_day_of_the_window() {
    let window = window(Tz::UTC, utc(2027, 1, 2, 12, 0), 1, 3);
    for (block_hours, count) in [(1, 120), (4, 30), (24, 5)] {
        let plan = capture("News 24/7", &blocks_strategy(None, "{name}", block_hours), &window).expect("blocks");

        let programmes = expanded(&plan, &window, &[]);

        assert_eq!(programmes.len(), count, "{block_hours}");
        assert_eq!(programmes.first().map(|p| p.start), Some(utc(2027, 1, 1, 0, 0)));
        assert_eq!(programmes.last().map(|p| p.stop), Some(utc(2027, 1, 6, 0, 0)));
        assert!(programmes.windows(2).all(|pair| pair[0].stop == pair[1].start));
        assert!(programmes.iter().all(|p| p.title.as_deref() == Some("News 24/7")));
    }
}

#[test]
fn blocks_follow_the_local_day_across_a_clock_change() {
    let window = window(Europe::Berlin, utc(2027, 3, 28, 12, 0), 0, 0);
    let plan = capture("News", &blocks_strategy(None, "{name}", 1), &window).expect("blocks");

    let programmes = expanded(&plan, &window, &[]);

    assert_eq!(programmes.len(), 23);
    assert_eq!(window_bounds(&window).expect("bounds"), (utc(2027, 3, 27, 23, 0), utc(2027, 3, 28, 22, 0)));
}

#[test]
fn the_channel_name_pattern_selects_and_names_channels() {
    let window = window(Tz::UTC, utc(2027, 1, 2, 12, 0), 0, 0);
    let strategy = blocks_strategy(Some(r"^24/7[ :|-]+(?<title>.+)$"), "{title}", 24);

    let plan = capture("24/7 | The Office", &strategy, &window).expect("blocks");
    assert_eq!(rows(&expanded(&plan, &window, &[])), [(utc(2027, 1, 2, 0, 0), utc(2027, 1, 3, 0, 0), "The Office")]);
    assert_eq!(capture("The Office", &strategy, &window).map(|_| ()), Err(CaptureMiss::Pattern));
}

#[test]
fn long_titles_are_cut_at_a_character_boundary() {
    let window = window(Tz::UTC, utc(2027, 1, 2, 12, 0), 0, 0);
    let name = format!("a{}", "ü".repeat(400));

    let plan = capture(&name, &blocks_strategy(None, "{name}", 24), &window).expect("blocks");

    let GuidePlan::Blocks { title, .. } = plan else { panic!("blocks") };
    assert_eq!(title.as_ref(), format!("a{}", "ü".repeat(255)));
    assert_eq!(title.len(), 511);
}

fn filled_event(
    start: &str,
    upcoming: Option<&str>,
    ended: Option<&str>,
) -> (GuideWindow, NamePatternStrategy, String) {
    let mut strategy = event_strategy(r"(?<title>.+?) (?<date>\d\d\.\d\d) (?<start>\d{1,2}:\d{2})");
    strategy.date_format = Some("%d.%m".to_string());
    strategy.upcoming_title = upcoming.map(str::to_string);
    strategy.ended_title = ended.map(str::to_string);
    strategy.filler_block_hours = 12;
    (window(Tz::UTC, utc(2027, 1, 2, 12, 0), 0, 0), strategy, format!("Game {start}"))
}

#[test]
fn filler_surrounds_the_event() {
    let (window, strategy, name) = filled_event("02.01 14:00", Some("Soon"), Some("Over"));
    let plan = capture(&name, &pattern_strategy(strategy), &window).expect("event");

    let day = |hour| utc(2027, 1, 2, hour, 0);
    assert_eq!(
        rows(&expanded(&plan, &window, &[])),
        [
            (day(0), day(12), "Soon"),
            (day(12), day(14), "Soon"),
            (day(14), day(17), "Game"),
            (day(17), utc(2027, 1, 3, 0, 0), "Over"),
        ]
    );

    let (window, strategy, name) = filled_event("02.01 14:00", None, None);
    let plan = capture(&name, &pattern_strategy(strategy), &window).expect("event");
    assert_eq!(rows(&expanded(&plan, &window, &[])), [(day(14), day(17), "Game")]);
}

#[test]
fn an_event_outside_the_window_leaves_only_its_filler() {
    let bounds = (utc(2027, 1, 2, 0, 0), utc(2027, 1, 2, 12, 0), utc(2027, 1, 3, 0, 0));
    for (date, filler) in [("01.01 14:00", "Over"), ("04.01 14:00", "Soon")] {
        let (window, strategy, name) = filled_event(date, Some("Soon"), Some("Over"));
        let plan = capture(&name, &pattern_strategy(strategy), &window).expect("filler");

        assert_eq!(rows(&expanded(&plan, &window, &[])), [(bounds.0, bounds.1, filler), (bounds.1, bounds.2, filler)]);
    }

    let (window, strategy, name) = filled_event("01.01 14:00", Some("Soon"), None);
    assert_eq!(capture(&name, &pattern_strategy(strategy), &window).map(|_| ()), Err(CaptureMiss::Window));
    let (window, strategy, name) = filled_event("04.01 14:00", None, Some("Over"));
    assert_eq!(capture(&name, &pattern_strategy(strategy), &window).map(|_| ()), Err(CaptureMiss::Window));
}

#[test]
fn an_event_crossing_the_window_end_is_not_cut() {
    let (window, strategy, name) = filled_event("02.01 23:00", None, Some("Over"));
    let plan = capture(&name, &pattern_strategy(strategy), &window).expect("event");

    assert_eq!(rows(&expanded(&plan, &window, &[])), [(utc(2027, 1, 2, 23, 0), utc(2027, 1, 3, 2, 0), "Game")]);
}

#[test]
fn a_current_real_guide_keeps_blocks_away() {
    let window = window(Tz::UTC, utc(2027, 1, 2, 12, 0), 0, 0);
    let plan = capture("News", &blocks_strategy(None, "{name}", 4), &window).expect("blocks");
    let real = |from, to| EpgProgramme::new(utc(2027, 1, 2, from, 0), utc(2027, 1, 2, to, 0), "tp-gen.test".intern());

    assert_eq!(rows(&expanded(&plan, &window, &[real(20, 21)])), Vec::<(i64, i64, &str)>::new());
    // A guide that only covers the past does not block, its hours stay untouched.
    let starts: Vec<i64> = expanded(&plan, &window, &[real(5, 6)]).iter().map(|p| p.start).collect();
    let expected: Vec<i64> = [0, 8, 12, 16, 20].map(|hour| utc(2027, 1, 2, hour, 0)).to_vec();
    assert_eq!(starts, expected);
}

fn gap_settings(title: &str) -> Arc<IcsDummyConfig> {
    Arc::new(IcsDummyConfig {
        enabled: true,
        title: title.to_string(),
        description: String::new(),
        days_past: 1,
        days_future: 1,
        block_hours: 4,
        min_gap_minutes: 30,
    })
}

#[test]
fn gap_filling_matches_the_calendar_dummy_fill() {
    let now = utc(2027, 1, 2, 12, 0);
    let window = window(Europe::Berlin, now, 1, 1);
    let real: Vec<EpgProgramme> = [(12, 13, 0), (3, 5, 30), (13, 20, 0)]
        .map(|(from, to, minute)| {
            EpgProgramme::new(utc(2027, 1, 2, from, 0), utc(2027, 1, 2, to, minute), "real".intern())
        })
        .to_vec();
    let plan = capture("News", &GuideStrategy::GapFill(gap_settings("Nothing")), &window).expect("gaps");

    let filled = expanded(&plan, &window, &real);

    let mut dummy = real.clone();
    fill_dummy_gaps(
        &mut dummy,
        &"tp-gen.test".intern(),
        "Europe/Berlin",
        &gap_settings("Nothing"),
        DateTime::from_timestamp(now, 0).expect("now"),
    )
    .expect("dummy");
    dummy.retain(|p| p.title.is_some());
    assert_eq!(rows(&filled), rows(&dummy));
    assert!(!filled.is_empty());
}

#[test]
fn gap_filling_names_the_channel_and_shares_fixed_settings() {
    let window = window(Tz::UTC, utc(2027, 1, 2, 12, 0), 0, 0);
    let fixed = gap_settings("Nothing");
    let named = gap_settings("{name}: nothing");

    let plan = capture("News", &GuideStrategy::GapFill(Arc::clone(&fixed)), &window).expect("gaps");
    assert!(matches!(plan, GuidePlan::Gaps(config) if Arc::ptr_eq(&config, &fixed)));

    let plan = capture("News", &GuideStrategy::GapFill(named), &window).expect("gaps");
    assert!(matches!(plan, GuidePlan::Gaps(config) if config.title == "News: nothing"));
}

#[test]
fn gap_filling_empty_or_whitespace_title_falls_back_to_default_title() {
    let window = window(Tz::UTC, utc(2027, 1, 2, 12, 0), 0, 0);
    for raw_title in ["", "   "] {
        let plan = capture("News", &GuideStrategy::GapFill(gap_settings(raw_title)), &window).expect("gaps");
        let programmes = expanded(&plan, &window, &[]);
        assert_eq!(programmes.len(), 6);
        assert!(
            programmes.iter().all(|p| p.title.as_deref() == Some(DEFAULT_ICS_DUMMY_TITLE)),
            "raw_title={raw_title:?}, got={:?}",
            programmes.first().and_then(|p| p.title.as_deref())
        );
    }
}

#[test]
fn undated_event_with_end_uses_wall_clock_length_for_lookback() {
    let strategy = event_strategy(r"^(?<title>.+?) (?<start>\d{1,2}:\d{2})-(?<end>\d{1,2}:\d{2})$");
    let now = utc(2027, 1, 3, 0, 30);

    assert_eq!(
        event(strategy, "UFC 18:00-02:00", now),
        Ok((utc(2027, 1, 2, 18, 0), utc(2027, 1, 3, 2, 0), "UFC".to_string()))
    );
}
