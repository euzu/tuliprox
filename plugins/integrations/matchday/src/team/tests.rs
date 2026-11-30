//! Team channels against the SDK mock host: the reconcile result, the managed
//! channels and the guide windows.

use super::*;
use crate::{
    cache,
    model::{Event, Status, StatusState, Team},
    pipeline::{loaded::on_playlist_loaded, reconcile::reconcile},
    state::plans::StoredMember,
    time, Settings,
};
use tuliprox_plugin_sdk::mock;

/// 2026-11-29T12:00Z, a Sunday.
const NOW: i64 = 1_795_953_600;
/// Kickoff at 18:00Z the same day.
const KICKOFF: i64 = NOW + 6 * 3600;

fn chiefs() -> Team {
    Team {
        id: "12".to_string(),
        provider: "espn".to_string(),
        name: "Kansas City Chiefs".to_string(),
        short_name: "Chiefs".to_string(),
        abbreviation: "KC".to_string(),
        league: "nfl".to_string(),
        sport: "football".to_string(),
        location: Some("Kansas City".to_string()),
        logo_url: Some("https://a.espncdn.com/i/teamlogos/nfl/500/kc.png".to_string()),
        ..Team::default()
    }
}

fn lions() -> Team {
    Team {
        id: "8".to_string(),
        provider: "espn".to_string(),
        name: "Detroit Lions".to_string(),
        short_name: "Lions".to_string(),
        abbreviation: "DET".to_string(),
        league: "nfl".to_string(),
        sport: "football".to_string(),
        location: Some("Detroit".to_string()),
        logo_url: Some("https://a.espncdn.com/i/teamlogos/nfl/500/det.png".to_string()),
        ..Team::default()
    }
}

fn game(id: &str, start_unix: i64) -> Event {
    Event {
        id: id.to_string(),
        league: "nfl".to_string(),
        sport: "football".to_string(),
        name: "Detroit Lions at Kansas City Chiefs".to_string(),
        short_name: "DET @ KC".to_string(),
        start_unix,
        home: chiefs(),
        away: lions(),
        status: Status { state: StatusState::Scheduled, detail: None, period: None, clock: None },
        ..Event::default()
    }
}

fn final_game(id: &str, start_unix: i64) -> Event {
    Event {
        status: Status { state: StatusState::Final, detail: None, period: None, clock: None },
        home_score: Some(27),
        away_score: Some(24),
        ..game(id, start_unix)
    }
}

fn settings(team_extra: &str, lifecycle: &str) -> Settings {
    let settings = format!(
        r#"{{
            "leagues":["nfl"],
            "timezone":"UTC",
            "days_ahead":3,
            "sources":[{{"input":"Provider A","groups":["^Sports$"]}}],
            "teams":[{{"league":"nfl","team":"Detroit Lions"{team_extra}}}],
            "lifecycle":{lifecycle}
        }}"#
    );
    Settings::parse(&settings).expect("the test settings parse")
}

fn request() -> ManagedChannelRequest {
    ManagedChannelRequest {
        kind: DestinationKind::Target,
        name: "Main TV".to_string(),
        point: InsertionPoint::AfterFilter,
        inputs: vec!["Provider A".to_string()],
    }
}

fn seed_team(events: &[Event]) {
    cache::store_teams("nfl", &[chiefs(), lions()], cache::TTL_TEAM_INFO_SECS).expect("the team list is cached");
    cache::store_team_schedule("nfl", "8", events, cache::TTL_SCHEDULE_SECS).expect("the team schedule is cached");
}

fn live_channels() -> Vec<Channel> {
    vec![Channel {
        handle: 0,
        name: "Detroit Lions at Kansas City Chiefs".to_string(),
        title: String::new(),
        group: "Sports".to_string(),
        url: "https://provider.example/10.ts".to_string(),
        epg_id: None,
        logo: String::new(),
        chno: None,
        item_type: ItemType::Live,
        cluster: Cluster::Live,
        input_name: "Provider A".to_string(),
        input_stream_id: "10".to_string(),
        extra: Vec::new(),
    }]
}

#[test]
fn reconcile_returns_the_team_guide_channel_and_its_programmes() {
    mock::reset();
    mock::set_now(NOW);
    seed_team(&[final_game("evt-0", NOW - 3 * 86_400), game("evt-1", KICKOFF)]);
    let result = reconcile(&settings("", "{}"), &request()).expect("the reconcile succeeds");

    assert_eq!(result.guide_channels.len(), 1);
    let channel = &result.guide_channels[0];
    assert_eq!(channel.id, "DetroitLions.nfl");
    assert_eq!(channel.names, ["NFL | Detroit Lions"]);
    assert_eq!(channel.icon.as_deref(), Some("nfl/DetroitLions/logo.png?style=1&logo=true&fallback=true"));
    assert!(result.channels.is_empty(), "a guide team publishes no managed channel");

    let programme = result
        .programmes
        .iter()
        .find(|programme| programme.title.as_deref() == Some("NFL Football"))
        .expect("the game programme exists");
    assert_eq!(programme.channel, "DetroitLions.nfl");
    assert_eq!(programme.start, KICKOFF);
    assert_eq!(programme.stop, KICKOFF + 3 * 3600 + 1800, "football runs 3.5 hours");
    assert_eq!(programme.sub_title.as_deref(), Some("Detroit Lions at Kansas City Chiefs"));
    let categories: Vec<&str> = programme.categories.iter().map(|category| category.value.as_str()).collect();
    assert_eq!(categories, ["Sports", "Football", "Sports event"]);
    assert!(programme.is_new);
    assert!(!programme.is_live, "the game has not started");

    assert!(result.programmes.iter().all(|programme| programme.channel == "DetroitLions.nfl"));
    assert!(result.programmes.iter().all(|programme| programme.stop > programme.start));

    // The pregame register resolves `.next` against the same game.
    let pregame = result
        .programmes
        .iter()
        .find(|programme| {
            programme.title.as_deref().is_some_and(|title| title.starts_with("Coming up: NFL Football at "))
        })
        .expect("the pregame register fills the hours before kickoff");
    assert_eq!(pregame.sub_title.as_deref(), Some("Detroit Lions at Kansas City Chiefs"));
    assert!(pregame.start < KICKOFF && pregame.stop <= KICKOFF);
    for programme in &result.programmes {
        for text in [&programme.title, &programme.sub_title, &programme.description].into_iter().flatten() {
            assert!(!text.contains('{'), "an unresolved variable in `{text}`");
        }
    }

    let idle = result
        .programmes
        .iter()
        .find(|programme| programme.title.as_deref() == Some("No Detroit Lions Game Today"))
        .expect("the next day is idle");
    assert_eq!(idle.start, NOW + 12 * 3600, "the idle day starts at midnight UTC");
}

#[test]
fn a_managed_team_channel_carries_the_games_streams_inside_its_window() {
    mock::reset();
    mock::set_now(NOW);
    seed_team(&[game("evt-1", KICKOFF)]);
    cache::store("nfl", 20261129, &[game("evt-1", KICKOFF)], cache::TTL_TODAY_SECS).expect("the day is cached");
    let settings = settings(r#","mode":"managed""#, "{}");
    on_playlist_loaded(&settings, "Provider A", &live_channels()).expect("the hook succeeds");

    let result = reconcile(&settings, &request()).expect("the reconcile succeeds");
    let team_channel = result
        .channels
        .iter()
        .find(|channel| channel.id == "DetroitLions.nfl")
        .expect("the managed team channel exists");
    assert_eq!(team_channel.source_input, "Provider A");
    assert_eq!(team_channel.value.name, "NFL | Detroit Lions");
    assert_eq!(team_channel.value.group, "Football | NFL");
    assert_eq!(team_channel.value.url, "https://provider.example/10.ts");
    assert_eq!(team_channel.value.epg_id.as_deref(), Some("DetroitLions.nfl"));
    assert_eq!(team_channel.value.input_stream_id, "10");
    assert_eq!(team_channel.value.chno, None);
    assert_eq!(team_channel.failover_group, None);
    assert_eq!(team_channel.value.item_type, ItemType::Live);

    assert!(result.channels.iter().any(|channel| channel.id == "matchday-event-evt-1"), "the event channel stays");
    assert_eq!(result.guide_channels.len(), 1);
    assert!(result.programmes.iter().any(|programme| programme.channel == "DetroitLions.nfl"));
}

#[test]
fn a_persistent_team_without_a_game_keeps_only_its_guide_channel() {
    mock::reset();
    mock::set_now(NOW);
    // The next game is five days out: outside its lifecycle window, so no channel.
    seed_team(&[game("evt-9", NOW + 5 * 86_400)]);
    let settings = settings(r#","mode":"managed","lifecycle":"persistent""#, "{}");
    on_playlist_loaded(&settings, "Provider A", &live_channels()).expect("the hook succeeds");

    let result = reconcile(&settings, &request()).expect("the reconcile succeeds");
    assert!(result.channels.is_empty(), "no stream exists outside the game window");
    assert_eq!(result.guide_channels.len(), 1);
    let guide = &result.guide_channels[0];
    assert_eq!(guide.id, "DetroitLions.nfl");
    assert!(!result.programmes.is_empty(), "the idle guide stays");

    let reported = mock::logs().iter().any(|line| line.message.contains("no managed channel"));
    assert!(reported, "the omitted channel is reported: {:?}", mock::logs());
}

#[test]
fn a_managed_channel_appears_only_once_the_game_window_opens() {
    mock::reset();
    mock::set_now(NOW);
    seed_team(&[game("evt-1", KICKOFF)]);
    // The day outlives the test's jump to the evening.
    cache::store("nfl", 20261129, &[game("evt-1", KICKOFF)], cache::TTL_SCHEDULE_SECS).expect("the day is cached");
    // Create 30 minutes before kickoff; at noon the window is still closed.
    let settings = settings(r#","mode":"managed""#, r#"{"create":"before_event","pre_buffer_minutes":30}"#);
    on_playlist_loaded(&settings, "Provider A", &live_channels()).expect("the hook succeeds");

    let early = reconcile(&settings, &request()).expect("the reconcile succeeds");
    assert!(early.channels.is_empty(), "the window opens at 17:30Z");
    assert_eq!(early.guide_channels.len(), 1);

    mock::set_now(KICKOFF - 600);
    let inside = reconcile(&settings, &request()).expect("the reconcile succeeds");
    assert!(inside.channels.iter().any(|channel| channel.id == "DetroitLions.nfl"));
}

#[test]
fn a_team_without_upcoming_games_writes_the_offseason_idle_content() {
    mock::reset();
    mock::set_now(NOW);
    // Only a finished game from last week: nothing upcoming in the schedule.
    seed_team(&[final_game("evt-0", NOW - 7 * 86_400)]);
    let result = reconcile(&settings("", "{}"), &request()).expect("the reconcile succeeds");
    assert_eq!(result.guide_channels.len(), 1);
    let titles: Vec<&str> = result.programmes.iter().filter_map(|programme| programme.title.as_deref()).collect();
    assert!(titles.contains(&"No Detroit Lions Game Today"), "{titles:?}");
    let offseason = result
        .programmes
        .iter()
        .find(|programme| programme.sub_title.as_deref() == Some("No upcoming games scheduled"))
        .expect("the offseason register fills the idle days");
    assert_eq!(offseason.description.as_deref(), Some("No upcoming Detroit Lions games are scheduled."));
    assert!(result.channels.is_empty());
}

#[test]
fn the_programme_budget_caps_a_team_guide() {
    let events = [game("evt-1", KICKOFF)];
    let entry = TeamEntry {
        config: TeamSettings {
            league: "nfl".to_string(),
            team: "Detroit Lions".to_string(),
            ..TeamSettings::default()
        },
        team: lions(),
        channel_id: "DetroitLions.nfl".to_string(),
    };
    let mut schedules = std::collections::BTreeMap::new();
    schedules.insert(entry.schedule_key(), events.to_vec());
    let settings = settings("", "{}");
    let games = std::collections::BTreeMap::new();
    let entries = [entry];

    let full = plan(&TeamPlanInput {
        settings: &settings,
        tz: chrono_tz::Tz::UTC,
        now: NOW,
        entries: &entries,
        schedules: &schedules,
        games: &games,
        programme_budget: MAX_PROGRAMMES,
        channel_budget: MAX_CHANNELS,
        programme_deadline_unix: i64::MAX,
    });
    assert!(full.programmes.len() > 3);
    assert!(!full.capped);

    let capped = plan(&TeamPlanInput {
        settings: &settings,
        tz: chrono_tz::Tz::UTC,
        now: NOW,
        entries: &entries,
        schedules: &schedules,
        games: &games,
        programme_budget: 3,
        channel_budget: MAX_CHANNELS,
        programme_deadline_unix: i64::MAX,
    });
    assert_eq!(capped.programmes.len(), 3);
    assert!(capped.capped);
    assert_eq!(capped.guide_channels.len(), 1, "the channel itself still exists");
}

#[test]
fn a_team_guide_keeps_its_channel_but_drops_its_programmes_past_the_hook_budget() {
    mock::reset();
    mock::set_now(NOW);
    seed_team(&[game("evt-1", KICKOFF)]);
    let settings: Settings = settings("", "{}");
    let entry = TeamEntry {
        config: TeamSettings {
            league: "nfl".to_string(),
            team: "Detroit Lions".to_string(),
            ..TeamSettings::default()
        },
        team: lions(),
        channel_id: "DetroitLions.nfl".to_string(),
    };
    let schedules = load_schedules(std::slice::from_ref(&entry));
    let games = std::collections::BTreeMap::new();

    let full = plan(&TeamPlanInput {
        settings: &settings,
        tz: chrono_tz::UTC,
        now: NOW,
        entries: std::slice::from_ref(&entry),
        schedules: &schedules,
        games: &games,
        programme_budget: MAX_PROGRAMMES,
        channel_budget: MAX_CHANNELS,
        programme_deadline_unix: NOW + 10,
    });
    assert!(!full.programmes.is_empty(), "inside the budget the guide is rendered");

    let late = plan(&TeamPlanInput {
        settings: &settings,
        tz: chrono_tz::UTC,
        now: NOW,
        entries: &[entry],
        schedules: &schedules,
        games: &games,
        programme_budget: MAX_PROGRAMMES,
        channel_budget: MAX_CHANNELS,
        programme_deadline_unix: NOW,
    });
    assert_eq!(late.guide_channels.len(), 1, "the channel is still emitted");
    assert!(late.programmes.is_empty(), "no programme is rendered past the budget");
    assert_eq!(late.rendering_stopped, 1);
    let warnings = mock::logs().into_iter().filter(|line| line.message.contains("time budget")).collect::<Vec<_>>();
    assert_eq!(warnings.len(), 1, "one warning for the whole pass");
}

#[test]
fn a_team_without_a_cached_team_list_is_reported_and_skipped() {
    mock::reset();
    mock::set_now(NOW);
    // The schedule is cached but the team list is not.
    cache::store_team_schedule("nfl", "8", &[game("evt-1", KICKOFF)], cache::TTL_SCHEDULE_SECS)
        .expect("the schedule is cached");
    let result = reconcile(&settings("", "{}"), &request()).expect("the reconcile succeeds");
    assert!(result.guide_channels.is_empty());
    assert!(result.programmes.is_empty());
    assert!(mock::logs().iter().any(|line| line.message.contains("not in the cached team list")));
}

#[test]
fn the_window_rows_open_and_close_with_the_game() {
    let entry = TeamEntry {
        config: TeamSettings {
            league: "nfl".to_string(),
            team: "Detroit Lions".to_string(),
            ..TeamSettings::default()
        },
        team: lions(),
        channel_id: "DetroitLions.nfl".to_string(),
    };
    let mut schedules = std::collections::BTreeMap::new();
    schedules.insert(entry.schedule_key(), vec![game("evt-1", KICKOFF)]);
    let settings = settings("", r#"{"create":"before_event","pre_buffer_minutes":30}"#);
    let entries = [entry];

    let before = window_rows(&settings, NOW, &entries, &schedules);
    assert_eq!(before, ["team:DetroitLions.nfl:evt-1:false:false"]);

    let opened = window_rows(&settings, KICKOFF - 600, &entries, &schedules);
    assert_eq!(opened, ["team:DetroitLions.nfl:evt-1:true:false"]);

    let ended = window_rows(&settings, NOW + 13 * 3600, &entries, &schedules);
    assert_eq!(ended, ["team:DetroitLions.nfl:evt-1:true:true"]);
}

#[test]
fn a_managed_team_adds_its_season_state_to_the_window_rows() {
    let entry = TeamEntry {
        config: TeamSettings {
            league: "nfl".to_string(),
            team: "Detroit Lions".to_string(),
            mode: TeamMode::Managed,
            ..TeamSettings::default()
        },
        team: lions(),
        channel_id: "DetroitLions.nfl".to_string(),
    };
    let mut schedules = std::collections::BTreeMap::new();
    schedules.insert(entry.schedule_key(), vec![game("evt-1", NOW + 5 * 86_400)]);
    let settings = settings("", "{}");
    let entries = [entry];
    let rows = window_rows(&settings, NOW, &entries, &schedules);
    assert!(rows.contains(&"team:DetroitLions.nfl:persistent:season".to_string()), "{rows:?}");
}

#[test]
fn the_window_rows_read_the_schedules_through_the_guides_freshness_policy() {
    mock::reset();
    mock::set_now(NOW);
    seed_team(&[game("evt-1", KICKOFF)]);
    let entry = TeamEntry {
        config: TeamSettings {
            league: "nfl".to_string(),
            team: "Detroit Lions".to_string(),
            ..TeamSettings::default()
        },
        team: lions(),
        channel_id: "DetroitLions.nfl".to_string(),
    };
    let entries = [entry];
    let settings = settings("", "{}");

    let fresh = load_schedules(&entries);
    assert_eq!(fresh.len(), 1, "a fresh schedule is read");
    assert!(!window_rows(&settings, NOW, &entries, &fresh).is_empty());

    // Past its TTL the guide ignores the schedule, so the window rows must too.
    mock::advance(i64::from(cache::TTL_SCHEDULE_SECS));
    let stale = load_schedules(&entries);
    assert!(stale.is_empty(), "a stale schedule is not used to build a guide");
    let rows = window_rows(&settings, NOW, &entries, &stale);
    assert_eq!(rows, ["team:DetroitLions.nfl:no-games"], "a stale schedule has no game windows");
}

#[test]
fn a_configured_channel_id_wins_over_the_format() {
    mock::reset();
    mock::set_now(NOW);
    seed_team(&[game("evt-1", KICKOFF)]);
    let settings = settings(r#","channel_id":"lions-hd""#, "{}");
    let result = reconcile(&settings, &request()).expect("the reconcile succeeds");
    assert_eq!(result.guide_channels[0].id, "lions-hd");
    assert!(result.programmes.iter().all(|programme| programme.channel == "lions-hd"));
}

#[test]
fn an_id_the_host_would_reject_leaves_the_team_out() {
    mock::reset();
    mock::set_now(NOW);
    seed_team(&[game("evt-1", KICKOFF)]);
    let settings = settings(r#","channel_id":"bad id""#, "{}");
    let result = reconcile(&settings, &request()).expect("the reconcile succeeds");
    assert!(result.guide_channels.is_empty(), "a hand-set id with a space is left out");
    assert!(result.programmes.is_empty());
    assert!(mock::logs().iter().any(|line| line.message.contains("no usable channel id")));

    assert!(valid_channel_id("lions-hd"));
    assert!(valid_channel_id("DetroitLions.nfl"));
    assert!(!valid_channel_id(""));
    assert!(!valid_channel_id("  "));
    assert!(!valid_channel_id("a b"), "a space is rejected by the managed-channel contract");
    assert!(!valid_channel_id("a\u{0001}b"), "a control character rejects the snapshot");
    assert!(!valid_channel_id(&"x".repeat(MAX_CHANNEL_ID_BYTES + 1)));
}

#[test]
fn a_custom_channel_id_format_renders_every_team() {
    mock::reset();
    mock::set_now(NOW);
    seed_team(&[game("evt-1", KICKOFF)]);
    let mut settings = settings("", "{}");
    settings.channel_id_format = "{team_abbrev}-{league_id}".to_string();
    let result = reconcile(&settings, &request()).expect("the reconcile succeeds");
    assert_eq!(result.guide_channels[0].id, "det-nfl");
}

#[test]
fn a_stale_schedule_keeps_the_guide_and_drops_the_managed_channel() {
    mock::reset();
    mock::set_now(NOW);
    // A schedule cached before the refresh task's TTL ran out.
    seed_team(&[game("evt-1", KICKOFF)]);
    mock::advance(i64::from(cache::TTL_SCHEDULE_SECS));
    let result = reconcile(&settings(r#","mode":"managed""#, "{}"), &request()).expect("the reconcile succeeds");
    assert!(result.channels.is_empty());
    assert_eq!(result.guide_channels.len(), 1, "the guide channel exists without a schedule");
    assert!(result.programmes.is_empty(), "an unfetched schedule writes no invented guide");
    assert!(mock::logs().iter().any(|line| line.message.contains("its schedule is not cached yet")));
}

#[test]
fn the_lifecycle_verdicts_name_the_rule_that_kept_a_channel_away() {
    let timing = crate::lifecycle::TimingSettings::default();
    let template =
        crate::templates::model::Template::default_named("Default Team (Starter)").expect("the starter exists").clone();
    let season = [game("evt-1", NOW + 5 * 86_400)];
    let empty: [Event; 0] = [];
    let days = 30;

    assert_eq!(
        managed::absence_reason(TeamLifecycle::Persistent, &season, "8", days, NOW),
        "no game in its lifecycle window (next game `evt-1`)"
    );
    assert_eq!(
        managed::absence_reason(TeamLifecycle::Persistent, &empty, "8", days, NOW),
        "no game in its lifecycle window"
    );
    assert_eq!(
        managed::absence_reason(TeamLifecycle::GameDays, &season, "8", days, NOW),
        "no game in the lifecycle window (next game `evt-1`)"
    );
    assert_eq!(managed::absence_reason(TeamLifecycle::GameDays, &empty, "8", days, NOW), "no game in the next 30 days");
    assert_eq!(
        managed::absence_reason(TeamLifecycle::InSeason, &season, "8", days, NOW),
        "in season, but no game window is open (next game `evt-1`)"
    );
    assert_eq!(
        managed::absence_reason(TeamLifecycle::InSeason, &empty, "8", days, NOW),
        "off-season: no game in the next 30 days"
    );
    assert_eq!(
        managed::absence_reason(TeamLifecycle::InSeason, &[game("evt-2", NOW + 40 * 86_400)], "8", days, NOW),
        "off-season: no game in the next 30 days",
        "a game past the lookahead is off-season"
    );

    assert_eq!(managed::season_label(&season, "8", &template, &timing, NOW, days), "season");
    assert_eq!(managed::season_label(&empty, "8", &template, &timing, NOW, days), "off");
    assert_eq!(managed::season_label(&[game("evt-3", NOW - 1800)], "8", &template, &timing, NOW, days), "game");
}

#[test]
fn the_current_and_next_game_follow_the_window() {
    let timing = crate::lifecycle::TimingSettings::default();
    let template =
        crate::templates::model::Template::default_named("Default Team (Starter)").expect("the starter exists").clone();
    let live = game("evt-live", NOW - 1800);
    let later = game("evt-later", KICKOFF + 86_400);
    let schedule = [live.clone(), later];

    let current =
        managed::current_game(&schedule, "8", &template, &timing, NOW).expect("the game is inside its window");
    assert_eq!(current.id, "evt-live");
    let next = managed::next_game(&schedule, "8", NOW).expect("a game is upcoming");
    assert_eq!(next.id, "evt-later");
    assert!(managed::in_season(&schedule, "8", NOW, 30));
    assert!(!managed::in_season(&schedule, "8", NOW, 1), "the game is more than a day out");
}

/// The guide template selection prefers the assigned name and then the starter.
#[test]
fn the_team_template_selection_prefers_the_assignment() {
    let settings = settings(r#","template":"Custom Team""#, "{}");
    let templates = settings.templates();
    let selected = team_template(&templates, Some("Custom Team"), "football", "nfl").expect("a starter applies");
    assert_eq!(selected.name, "Default Team (Starter)", "an unknown assignment falls back to the starter");
    let soccer = team_template(&templates, None, "soccer", "eng.1").expect("a starter applies");
    assert_eq!(soccer.name, "Soccer Team (Starter)");
    let college = team_template(&templates, None, "football", "college-football").expect("a starter applies");
    assert_eq!(college.name, "College Team (Starter)");
}

#[test]
fn the_guide_window_starts_at_the_lookback_and_ends_after_the_output_days() {
    mock::reset();
    mock::set_now(NOW);
    seed_team(&[game("evt-1", KICKOFF)]);
    let result = reconcile(&settings("", "{}"), &request()).expect("the reconcile succeeds");
    let earliest = NOW - 6 * 3600;
    assert!(result.programmes.iter().all(|programme| programme.start >= earliest));
    let ended = time::local_date(&chrono_tz::Tz::UTC, NOW)
        .and_then(|today| time::shift(today, 14))
        .and_then(|cutoff| time::shift(cutoff, 1))
        .and_then(|after| time::day_start_unix(&chrono_tz::Tz::UTC, after))
        .expect("the window ends inside the calendar");
    assert!(result.programmes.iter().all(|programme| programme.start < ended), "{ended}");
}

/// A member the reconcile hands to a team channel comes from the plan.
#[test]
fn a_stored_member_carries_the_stream_identity() {
    let member = StoredMember {
        stream_key: "10".to_string(),
        input: "Provider A".to_string(),
        url: "https://provider.example/10.ts".to_string(),
        name: "Detroit Lions at Kansas City Chiefs".to_string(),
        provider_stream_id: "10".to_string(),
    };
    let channel = managed::channel("NFL | Detroit Lions", "", "DetroitLions.nfl", "Football | NFL", &member);
    assert_eq!(channel.id, "DetroitLions.nfl");
    assert_eq!(channel.value.url, member.url);
    assert_eq!(channel.value.input_stream_id, "10");
}

#[test]
fn the_team_guide_renders_both_sides_cached_records() {
    mock::reset();
    mock::set_now(NOW);
    seed_team(&[game("evt-1", KICKOFF)]);
    let lions_record = crate::model::TeamStats {
        record: "10-7".to_string(),
        wins: 10,
        losses: 7,
        ..crate::model::TeamStats::default()
    };
    let chiefs_record = crate::model::TeamStats {
        record: "8-4".to_string(),
        wins: 8,
        losses: 4,
        rank: Some(3),
        ..crate::model::TeamStats::default()
    };
    cache::store_team_stats("nfl", "8", Some(&lions_record), cache::TTL_TEAM_STATS_SECS).expect("stats are cached");
    cache::store_team_stats("nfl", "12", Some(&chiefs_record), cache::TTL_TEAM_STATS_SECS).expect("stats are cached");

    let result = reconcile(&settings("", "{}"), &request()).expect("the reconcile succeeds");
    let pregame = result
        .programmes
        .iter()
        .find(|programme| {
            programme.title.as_deref().is_some_and(|title| title.starts_with("Coming up: NFL Football at "))
        })
        .expect("the pregame register fills the hours before kickoff");
    let description = pregame.description.as_deref().unwrap_or_default();
    assert_eq!(
        description, "The Kansas City Chiefs (8-4) host the Detroit Lions (10-7) tonight at 6:00 PM UTC.",
        "both sides carry their cached record"
    );
}
