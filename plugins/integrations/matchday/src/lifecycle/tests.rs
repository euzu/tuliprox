//! Planner tests: duplicate modes, keywords, feed separation, timing gates,
//! template routing, live pinning and numbering.

use super::*;
use crate::{
    model::{Status, StatusState},
    numbering::StabilityMode,
    templates::{model::Template, testing},
};

const NOW: i64 = 1_800_000_000;
const IN_TWO_HOURS: i64 = NOW + 2 * 3600;

fn settings() -> LifecycleSettings {
    let mut settings = LifecycleSettings::default();
    settings.timing.timezone = "UTC".to_string();
    settings.numbering.timezone = "UTC".to_string();
    settings
}

fn team(id: &str, name: &str, league: &str, sport: &str) -> crate::model::Team {
    testing::team(id, name, name, &name.chars().take(3).collect::<String>().to_uppercase(), league, sport)
}

fn make_event(id: &str, league: &str, sport: &str, start_unix: i64) -> Event {
    let mut event =
        testing::event(team("10", "Home", league, sport), team("20", "Away", league, sport), league, sport, start_unix);
    event.id = id.to_string();
    event
}

fn input(events: Vec<Event>, streams: Vec<MatchedStream>, settings: LifecycleSettings) -> LifecycleInput {
    LifecycleInput {
        events: events.into_iter().map(|event| (event.id.clone(), event)).collect(),
        streams,
        now_unix: NOW,
        settings,
        ..LifecycleInput::default()
    }
}

fn stream(key: &str, event_id: &str, name: &str) -> MatchedStream { MatchedStream::new(key, name, event_id) }

fn assignment(template: &str, sports: Option<&[&str]>, leagues: Option<&[&str]>) -> TemplateAssignment {
    TemplateAssignment {
        template: template.to_string(),
        sports: sports.map(|sports| sports.iter().map(|sport| (*sport).to_string()).collect()),
        leagues: leagues.map(|leagues| leagues.iter().map(|league| (*league).to_string()).collect()),
    }
}

#[test]
fn consolidate_folds_the_streams_of_one_event_into_one_channel() {
    let mut ordering = OrderingSettings::default();
    ordering.rules.push(ordering::OrderingRule {
        rule_type: ordering::RuleType::M3u,
        value: "Good".to_string(),
        priority: 1,
        ..Default::default()
    });
    let mut settings = settings();
    settings.ordering = ordering;
    let event = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    let mut first = stream("m3u:1", "e1", "Game feed");
    first.input_name = "Other".to_string();
    let mut second = stream("m3u:2", "e1", "Game feed 4K");
    second.input_name = "Good".to_string();
    let plan = plan_channels(input(vec![event], vec![first, second], settings));

    assert_eq!(plan.channels.len(), 1);
    let channel = &plan.channels[0];
    assert_eq!(channel.id, "matchday-event-e1");
    assert_eq!(channel.number, Some(101));
    assert_eq!(
        channel.members.iter().map(|member| member.stream_key.as_str()).collect::<Vec<_>>(),
        vec!["m3u:2", "m3u:1"],
        "the ordering rule promotes the Good input"
    );
    assert_eq!(channel.members[0].priority, 1);
    assert!(plan.dropped.is_empty());
}

#[test]
fn separate_gives_each_stream_its_own_channel() {
    let mut settings = settings();
    settings.duplicate_mode = DuplicateMode::Separate;
    let event = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    let plan = plan_channels(input(
        vec![event],
        vec![stream("m3u:1", "e1", "Game A"), stream("m3u:2", "e1", "Game B")],
        settings,
    ));
    assert_eq!(plan.channels.len(), 2);
    assert_eq!(plan.ids(), vec!["matchday-event-e1-stream-m3u-1", "matchday-event-e1-stream-m3u-2"]);
    assert_eq!(plan.channels[0].number, Some(101));
    assert_eq!(plan.channels[1].number, Some(102));
    assert_eq!(plan.channels[0].members.len(), 1);
}

#[test]
fn ignore_keeps_the_first_stream_and_drops_the_rest() {
    let mut settings = settings();
    settings.duplicate_mode = DuplicateMode::Ignore;
    let event = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    let plan = plan_channels(input(
        vec![event],
        vec![stream("m3u:1", "e1", "Game A"), stream("m3u:2", "e1", "Game B")],
        settings,
    ));
    assert_eq!(plan.channels.len(), 1);
    assert_eq!(plan.channels[0].members.len(), 1);
    assert_eq!(plan.channels[0].members[0].stream_key, "m3u:1");
    assert_eq!(plan.dropped.len(), 1);
    assert_eq!(plan.dropped[0].reason, DropReason::DuplicateIgnored);
    assert_eq!(plan.dropped[0].stream_key.as_deref(), Some("m3u:2"));
}

#[test]
fn a_separate_keyword_overrides_the_global_mode() {
    let mut settings = settings();
    settings.keywords = vec![ExceptionKeyword {
        label: "Spanish".to_string(),
        terms: vec!["Spanish".to_string()],
        behavior: DuplicateMode::Separate,
        enabled: true,
        ..ExceptionKeyword::default()
    }];
    let event = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    let plan = plan_channels(input(
        vec![event],
        vec![stream("m3u:1", "e1", "Game"), stream("m3u:2", "e1", "Game Spanish")],
        settings,
    ));
    assert_eq!(
        plan.ids(),
        vec!["matchday-event-e1", "matchday-event-e1-spanish-stream-m3u-2"],
        "separate mode keys each channel by its stream"
    );
    assert_eq!(plan.channels[1].keyword.as_deref(), Some("Spanish"));
    assert_eq!(plan.channels[1].name_inputs.keyword_display, "Spanish");
}

#[test]
fn an_ignore_keyword_drops_the_stream_before_any_channel_exists() {
    let mut settings = settings();
    settings.keywords = vec![ExceptionKeyword {
        label: "Spanish".to_string(),
        terms: vec!["Spanish".to_string()],
        behavior: DuplicateMode::Ignore,
        enabled: true,
        ..ExceptionKeyword::default()
    }];
    let event = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    let plan = plan_channels(input(
        vec![event],
        vec![stream("m3u:1", "e1", "Game"), stream("m3u:2", "e1", "Game Spanish")],
        settings,
    ));
    assert_eq!(plan.channels.len(), 1);
    assert_eq!(
        plan.dropped.iter().map(|dropped| dropped.reason.clone()).collect::<Vec<_>>(),
        vec![DropReason::KeywordIgnored("Spanish".to_string())]
    );
}

#[test]
fn a_provided_keyword_overrides_the_mode_without_re_matching() {
    let mut settings = settings();
    settings.keywords = vec![ExceptionKeyword {
        label: "4K".to_string(),
        terms: vec!["4K".to_string()],
        behavior: DuplicateMode::Separate,
        enabled: true,
        ..ExceptionKeyword::default()
    }];
    let event = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    let mut with_keyword = stream("m3u:2", "e1", "Plain name");
    with_keyword.keyword = Some("4K".to_string());
    let plan = plan_channels(input(vec![event], vec![stream("m3u:1", "e1", "Game"), with_keyword], settings));
    assert_eq!(plan.ids(), vec!["matchday-event-e1", "matchday-event-e1-4k-stream-m3u-2"]);
}

#[test]
fn feed_separation_splits_home_and_away_and_can_ignore_the_unlabelled() {
    let mut settings = settings();
    settings.feed_separation.enabled = true;
    settings.feed_separation.unlabeled = UnlabeledStreams::Ignore;
    let event = make_event("e1", "mlb", "baseball", IN_TWO_HOURS);
    let mut home = stream("m3u:1", "e1", "Game Home");
    home.feed_side = Some(FeedSide::Home);
    home.feed_team_id = Some("10".to_string());
    let mut away = stream("m3u:2", "e1", "Game Away");
    away.feed_side = Some(FeedSide::Away);
    away.feed_team_id = Some("20".to_string());
    let unlabelled = stream("m3u:3", "e1", "Game");
    let plan = plan_channels(input(vec![event], vec![home, away, unlabelled], settings));

    assert_eq!(plan.ids(), vec!["matchday-event-e1-feed-10", "matchday-event-e1-feed-20"]);
    assert_eq!(plan.channels[0].feed_side, Some(FeedSide::Home));
    assert_eq!(plan.channels[0].name_inputs.feed_team.as_deref(), Some("Home"));
    assert_eq!(plan.channels[1].feed_side, Some(FeedSide::Away));
    assert_eq!(plan.dropped.len(), 1);
    assert_eq!(plan.dropped[0].reason, DropReason::FeedUnlabelled);
}

#[test]
fn feed_separation_that_is_off_keys_by_the_event_only() {
    let event = make_event("e1", "mlb", "baseball", IN_TWO_HOURS);
    let mut home = stream("m3u:1", "e1", "Game Home");
    home.feed_side = Some(FeedSide::Home);
    home.feed_team_id = Some("10".to_string());
    let mut away = stream("m3u:2", "e1", "Game Away");
    away.feed_side = Some(FeedSide::Away);
    away.feed_team_id = Some("20".to_string());
    let plan = plan_channels(input(vec![event], vec![home, away], settings()));
    assert_eq!(plan.ids(), vec!["matchday-event-e1"]);
    assert_eq!(plan.channels[0].members.len(), 2);
    assert_eq!(plan.channels[0].feed_side, None, "a side on a member must not label the shared channel");
}

#[test]
fn a_past_event_is_excluded() {
    let mut settings = settings();
    settings.timing.delete = DeleteTiming::AfterEvent;
    settings.timing.post_buffer_minutes = 60;
    let event = make_event("e1", "mlb", "baseball", NOW - 10 * 3600);
    let plan = plan_channels(input(vec![event], vec![stream("m3u:1", "e1", "Game")], settings));
    assert!(plan.channels.is_empty());
    assert_eq!(plan.dropped.len(), 1);
    assert_eq!(plan.dropped[0].reason, DropReason::Excluded(ExcludedReason::EventPast));
}

#[test]
fn an_event_before_its_create_window_is_excluded() {
    let event = make_event("e1", "nfl", "football", NOW + 5 * 24 * 3600);
    let plan = plan_channels(input(vec![event], vec![stream("m3u:1", "e1", "Game")], settings()));
    assert!(plan.channels.is_empty());
    assert_eq!(plan.dropped[0].reason, DropReason::Excluded(ExcludedReason::BeforeWindow));
}

#[test]
fn racing_session_channels_open_with_their_own_session() {
    let mut settings = settings();
    settings.timing.create = CreateTiming::BeforeEvent;
    settings.timing.pre_buffer_minutes = 60;
    let mut event = make_event("9001", "f1", "racing", NOW + 3600);
    event.sessions = vec![
        crate::model::RacingSession {
            code: "fp1".to_string(),
            name: "Practice 1".to_string(),
            start_unix: NOW + 3600,
            ..Default::default()
        },
        crate::model::RacingSession {
            code: "race".to_string(),
            name: "Race".to_string(),
            start_unix: NOW + 30 * 3600,
            ..Default::default()
        },
    ];
    let mut practice = stream("m3u:1", "9001", "Practice");
    practice.segment = Some("fp1".to_string());
    let mut race = stream("m3u:2", "9001", "Race");
    race.segment = Some("race".to_string());
    let plan = plan_channels(input(vec![event], vec![practice, race], settings));
    assert_eq!(plan.ids(), vec!["matchday-event-9001-fp1"], "{:?}", plan.dropped);
    assert_eq!(plan.channels[0].create_at_unix, NOW);
    assert_eq!(plan.dropped[0].reason, DropReason::Excluded(ExcludedReason::BeforeWindow));
}

#[test]
fn a_postponed_event_is_dropped_and_its_channel_removed() {
    let mut settings = settings();
    settings.timing.create_postponed = false;
    let mut event = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    event.status = Status { state: StatusState::Postponed, ..Status::default() };
    let mut plan_input = input(vec![event], vec![stream("m3u:1", "e1", "Game")], settings);
    plan_input.previous = vec![PreviousChannel {
        id: "matchday-event-e1".to_string(),
        event_id: "e1".to_string(),
        number: Some(101),
        locked: true,
        members: vec![PreviousMember { input: String::new(), stream_key: "m3u:9".to_string() }],
        ..PreviousChannel::default()
    }];
    let plan = plan_channels(plan_input);
    assert!(plan.channels.is_empty());
    assert_eq!(plan.dropped[0].reason, DropReason::Excluded(ExcludedReason::EventPostponed));
    assert_eq!(
        plan.removed,
        vec![RemovedChannel {
            id: "matchday-event-e1".to_string(),
            number: Some(101),
            reason: RemovalReason::EventPostponed,
        }]
    );
}

#[test]
fn the_league_assignment_wins_over_sport_and_default() {
    let mut settings = settings();
    settings.templates = Template::defaults().to_vec();
    settings.template_assignments = vec![
        assignment("Default Event (Starter)", None, None),
        assignment("Soccer Club Event (Starter)", Some(&["soccer"]), None),
        assignment("Combat Event (Starter)", None, Some(&["ufc"])),
    ];
    let ufc = make_event("ufc1", "ufc", "mma", IN_TWO_HOURS);
    let soccer = make_event("soc1", "eng.1", "soccer", IN_TWO_HOURS);
    let nfl = make_event("nfl1", "nfl", "football", IN_TWO_HOURS);
    let plan = plan_channels(input(
        vec![ufc, soccer, nfl],
        vec![
            stream("m3u:1", "ufc1", "UFC Fight Night"),
            stream("m3u:2", "soc1", "Arsenal at Chelsea"),
            stream("m3u:3", "nfl1", "Lions at Packers"),
        ],
        settings,
    ));
    let by_event = |event_id: &str| {
        plan.channels
            .iter()
            .find(|channel| channel.event_id == event_id)
            .and_then(|channel| channel.template.as_ref())
            .map(|template| (template.selection.template.clone(), template.selection.scope))
    };
    assert_eq!(by_event("ufc1"), Some(("Combat Event (Starter)".to_string(), AssignmentScope::League)));
    assert_eq!(by_event("soc1"), Some(("Soccer Club Event (Starter)".to_string(), AssignmentScope::Sport)));
    assert_eq!(by_event("nfl1"), Some(("Default Event (Starter)".to_string(), AssignmentScope::Default)));
    assert!(plan
        .channels
        .iter()
        .all(|channel| channel.template.as_ref().is_some_and(|template| template.channel_name_format.is_some())));
}

#[test]
fn an_unassigned_event_is_dropped_when_a_template_catalog_is_configured() {
    let mut settings = settings();
    settings.template_assignments = vec![assignment("Combat Event (Starter)", None, Some(&["ufc"]))];
    let nfl = make_event("nfl1", "nfl", "football", IN_TWO_HOURS);
    let plan = plan_channels(input(vec![nfl], vec![stream("m3u:1", "nfl1", "Game")], settings));
    assert!(plan.channels.is_empty());
    assert_eq!(plan.dropped[0].reason, DropReason::Excluded(ExcludedReason::NoEventTemplate));
}

#[test]
fn no_template_catalog_leaves_the_template_step_to_the_renderer() {
    let nfl = make_event("nfl1", "nfl", "football", IN_TWO_HOURS);
    let plan = plan_channels(input(vec![nfl], vec![stream("m3u:1", "nfl1", "Game")], settings()));
    assert_eq!(plan.channels.len(), 1);
    assert_eq!(plan.channels[0].template, None);
}

#[test]
fn the_live_pin_keeps_the_watched_stream_first_and_retains_known_streams() {
    let mut settings = settings();
    settings.timing.delete = DeleteTiming::AfterEvent;
    settings.timing.post_buffer_minutes = 60;
    let event = make_event("e1", "mlb", "baseball", NOW - 3600);
    let mut plan_input = input(vec![event], vec![stream("m3u:new", "e1", "New feed")], settings);
    plan_input.previous = vec![PreviousChannel {
        id: "matchday-event-e1".to_string(),
        event_id: "e1".to_string(),
        number: Some(101),
        locked: true,
        members: vec![PreviousMember { input: String::new(), stream_key: "m3u:old".to_string() }],
        ..PreviousChannel::default()
    }];
    let plan = plan_channels(plan_input);
    let channel = &plan.channels[0];
    assert!(channel.live);
    assert_eq!(
        channel.members.iter().map(|member| member.stream_key.as_str()).collect::<Vec<_>>(),
        vec!["m3u:old", "m3u:new"],
        "the kept stream is retained and pinned first"
    );
    assert_eq!(channel.live_pinned.as_deref(), Some("m3u:old"));
    assert!(channel.members[0].live_pinned);
}

#[test]
fn a_finished_event_releases_the_streams() {
    let mut settings = settings();
    settings.timing.delete = DeleteTiming::AfterEvent;
    settings.timing.post_buffer_minutes = 600;
    settings.timing.include_final_events = true;
    let mut event = make_event("e1", "mlb", "baseball", NOW - 3600);
    event.status.state = StatusState::Final;
    let mut plan_input = input(vec![event], vec![stream("m3u:new", "e1", "New feed")], settings);
    plan_input.previous = vec![PreviousChannel {
        id: "matchday-event-e1".to_string(),
        event_id: "e1".to_string(),
        number: Some(101),
        locked: true,
        members: vec![PreviousMember { input: String::new(), stream_key: "m3u:old".to_string() }],
        ..PreviousChannel::default()
    }];
    let plan = plan_channels(plan_input);
    assert_eq!(plan.channels.len(), 1);
    assert_eq!(
        plan.channels[0].members.iter().map(|member| member.stream_key.as_str()).collect::<Vec<_>>(),
        vec!["m3u:new"],
        "a final event no longer keeps its old stream"
    );
}

#[test]
fn a_sticky_number_is_kept_for_a_surviving_channel() {
    let mut settings = settings();
    settings.numbering.stability = StabilityMode::Gap;
    settings.numbering.gap_size = 3;
    let event = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    let other = make_event("e2", "nba", "basketball", IN_TWO_HOURS + 3600);
    let mut plan_input =
        input(vec![event, other], vec![stream("m3u:1", "e1", "Game"), stream("m3u:2", "e2", "Other game")], settings);
    plan_input.previous = vec![PreviousChannel {
        id: "matchday-event-e1".to_string(),
        event_id: "e1".to_string(),
        number: Some(500),
        locked: true,
        members: vec![PreviousMember { input: String::new(), stream_key: "m3u:1".to_string() }],
        ..PreviousChannel::default()
    }];
    plan_input.last_reset_unix = Some(NOW);
    let plan = plan_channels(plan_input);
    let e1 = plan.channels.iter().find(|channel| channel.event_id == "e1").expect("e1");
    let e2 = plan.channels.iter().find(|channel| channel.event_id == "e2").expect("e2");
    assert_eq!(e1.number, Some(500));
    assert_eq!(e2.number, Some(503), "a new channel slots after the held one with a full gap");
}

#[test]
fn channel_groups_resolve_their_wildcards() {
    let mut settings = settings();
    settings.group.mode = "{sport} | {league}".to_string();
    settings.group.static_group = "Sports".to_string();
    let nfl = make_event("nfl1", "nfl", "football", IN_TWO_HOURS);
    let plan = plan_channels(input(vec![nfl], vec![stream("m3u:1", "nfl1", "Game")], settings));
    assert_eq!(plan.channels[0].group, "Football | NFL");
}

#[test]
fn an_unresolved_group_wildcard_falls_back_to_the_static_group() {
    let mut settings = settings();
    settings.group.mode = "{conference} | {sport}".to_string();
    settings.group.static_group = "Sports".to_string();
    let nfl = make_event("nfl1", "nfl", "football", IN_TWO_HOURS);
    let plan = plan_channels(input(vec![nfl], vec![stream("m3u:1", "nfl1", "Game")], settings));
    assert_eq!(plan.channels[0].group, "Sports");
}

#[test]
fn a_pinned_block_carries_its_group_and_number() {
    let mut settings = settings();
    settings.numbering.pins = vec![crate::numbering::NumberingPin {
        scope: crate::numbering::PinScope::League,
        sport: "football".to_string(),
        league_code: Some("nfl".to_string()),
        start: 1700,
        channel_group_mode: Some("{league} Games".to_string()),
        ..crate::numbering::NumberingPin::default()
    }];
    let nfl = make_event("nfl1", "nfl", "football", IN_TWO_HOURS);
    let plan = plan_channels(input(vec![nfl], vec![stream("m3u:1", "nfl1", "Game")], settings));
    assert_eq!(plan.channels[0].number, Some(1700));
    assert_eq!(plan.channels[0].group, "NFL Games");
}

#[test]
fn occupied_numbers_are_skipped() {
    let nfl = make_event("nfl1", "nfl", "football", IN_TWO_HOURS);
    let mut plan_input = input(vec![nfl], vec![stream("m3u:1", "nfl1", "Game")], settings());
    plan_input.occupied_numbers = [101, 102].into_iter().collect();
    let plan = plan_channels(plan_input);
    assert_eq!(plan.channels[0].number, Some(103));
}

#[test]
fn an_exhausted_range_drops_the_channel_with_its_reason() {
    let mut settings = settings();
    settings.numbering.range_end = Some(101);
    let first = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    let second = make_event("e2", "nfl", "football", IN_TWO_HOURS + 3600);
    let plan = plan_channels(input(
        vec![first, second],
        vec![stream("m3u:1", "e1", "Game"), stream("m3u:2", "e2", "Game 2")],
        settings,
    ));
    assert_eq!(plan.channels.len(), 1);
    assert_eq!(plan.dropped.len(), 1);
    assert_eq!(plan.dropped[0].reason, DropReason::NoChannelNumber);
    assert_eq!(plan.dropped[0].channel_id.as_deref(), Some("matchday-event-e2"));
}

#[test]
fn a_previous_channel_that_is_no_longer_matched_is_removed() {
    let mut plan_input = input(vec![], vec![], settings());
    plan_input.previous = vec![PreviousChannel {
        id: "matchday-event-gone".to_string(),
        event_id: "gone".to_string(),
        number: Some(150),
        locked: true,
        members: Vec::new(),
        ..PreviousChannel::default()
    }];
    let plan = plan_channels(plan_input);
    assert_eq!(
        plan.removed,
        vec![RemovedChannel {
            id: "matchday-event-gone".to_string(),
            number: Some(150),
            reason: RemovalReason::NoLongerMatched,
        }]
    );
}

#[test]
fn a_previous_channel_inside_its_window_is_carried() {
    let mut settings = settings();
    settings.timing.delete = DeleteTiming::AfterEvent;
    settings.timing.post_buffer_minutes = 60;
    settings.numbering.stability = StabilityMode::Strict;
    let event = make_event("e1", "nfl", "football", NOW + 3600);
    let mut plan_input = input(vec![event], vec![], settings);
    plan_input.last_reset_unix = Some(NOW);
    plan_input.previous = vec![PreviousChannel {
        id: "matchday-event-e1".to_string(),
        event_id: "e1".to_string(),
        number: Some(105),
        locked: true,
        members: vec![PreviousMember { input: String::new(), stream_key: "m3u:old".to_string() }],
        ..PreviousChannel::default()
    }];
    let plan = plan_channels(plan_input);
    assert_eq!(plan.ids(), vec!["matchday-event-e1"]);
    assert_eq!(plan.channels[0].number, Some(105));
    assert_eq!(
        plan.channels[0].members.iter().map(|member| member.stream_key.as_str()).collect::<Vec<_>>(),
        vec!["m3u:old"]
    );
    assert!(plan.removed.is_empty());
}

#[test]
fn switching_the_feed_separation_replaces_the_previous_channels() {
    let event = make_event("e1", "mlb", "baseball", IN_TWO_HOURS);
    let mut home = stream("m3u:1", "e1", "Game Home");
    home.feed_side = Some(FeedSide::Home);
    home.feed_team_id = Some("10".to_string());
    let mut away = stream("m3u:2", "e1", "Game Away");
    away.feed_side = Some(FeedSide::Away);
    away.feed_team_id = Some("20".to_string());
    let previous = |id: &str, feed_team: Option<&str>, streams: &[&str]| PreviousChannel {
        id: id.to_string(),
        event_id: "e1".to_string(),
        feed_team_id: feed_team.map(str::to_string),
        members: streams
            .iter()
            .map(|key| PreviousMember { input: String::new(), stream_key: (*key).to_string() })
            .collect(),
        ..PreviousChannel::default()
    };

    let mut separated = settings();
    separated.feed_separation.enabled = true;
    let mut plan_input = input(vec![event.clone()], vec![home.clone(), away.clone()], separated);
    plan_input.previous = vec![previous("matchday-event-e1", None, &["m3u:1", "m3u:2"])];
    let plan = plan_channels(plan_input);
    assert_eq!(plan.ids(), vec!["matchday-event-e1-feed-10", "matchday-event-e1-feed-20"]);
    assert_eq!(plan.removed.len(), 1);
    assert_eq!(plan.removed[0].reason, RemovalReason::Replaced);

    let mut plan_input = input(vec![event], vec![home, away], settings());
    plan_input.previous = vec![
        previous("matchday-event-e1-feed-10", Some("10"), &["m3u:1"]),
        previous("matchday-event-e1-feed-20", Some("20"), &["m3u:2"]),
    ];
    let plan = plan_channels(plan_input);
    assert_eq!(plan.ids(), vec!["matchday-event-e1"]);
    assert_eq!(plan.removed.len(), 2);
}

#[test]
fn a_stream_key_from_another_input_does_not_replace_the_previous_channel() {
    let event = make_event("e1", "mlb", "baseball", IN_TWO_HOURS);
    let mut planned_stream = stream("m3u:1", "e1", "Game");
    planned_stream.input_name = "InputA".to_string();
    let mut plan_input = input(vec![event], vec![planned_stream], settings());
    plan_input.previous = vec![PreviousChannel {
        id: "matchday-event-e1-old".to_string(),
        event_id: "e1".to_string(),
        members: vec![PreviousMember { input: "InputB".to_string(), stream_key: "m3u:1".to_string() }],
        ..PreviousChannel::default()
    }];
    let plan = plan_channels(plan_input);
    assert!(
        !plan.removed.iter().any(|removed| removed.reason == RemovalReason::Replaced),
        "the same key in another input is a different stream: {:?}",
        plan.removed
    );
}

#[test]
fn a_stream_of_another_game_with_a_numeric_id_does_not_replace_the_previous_channel() {
    let game_200 = make_event("mlbstats-200", "mlb", "baseball", IN_TWO_HOURS);
    let mut plan_input = input(vec![game_200], vec![stream("m3u:2", "mlbstats-200", "Game two")], settings());
    plan_input.previous = vec![PreviousChannel {
        id: "matchday-event-mlbstats-100".to_string(),
        event_id: "mlbstats-100".to_string(),
        members: vec![PreviousMember { input: String::new(), stream_key: "m3u:2".to_string() }],
        ..PreviousChannel::default()
    }];
    let plan = plan_channels(plan_input);
    assert!(
        !plan.removed.iter().any(|removed| removed.reason == RemovalReason::Replaced),
        "mlbstats-100 and mlbstats-200 are different events: {:?}",
        plan.removed
    );
}

#[test]
fn a_previous_channel_past_its_delete_time_is_removed() {
    let mut settings = settings();
    settings.timing.delete = DeleteTiming::AfterEvent;
    settings.timing.post_buffer_minutes = 60;
    let event = make_event("e1", "mlb", "baseball", NOW - 10 * 3600);
    let mut plan_input = input(vec![event], vec![], settings);
    plan_input.previous = vec![PreviousChannel {
        id: "matchday-event-e1".to_string(),
        event_id: "e1".to_string(),
        number: Some(101),
        locked: true,
        ..PreviousChannel::default()
    }];
    let plan = plan_channels(plan_input);
    assert!(plan.channels.is_empty());
    assert_eq!(
        plan.removed,
        vec![RemovedChannel {
            id: "matchday-event-e1".to_string(),
            number: Some(101),
            reason: RemovalReason::EventPast,
        }]
    );
}

#[test]
fn an_unknown_event_drops_the_stream() {
    let plan = plan_channels(input(vec![], vec![stream("m3u:1", "missing", "Game")], settings()));
    assert!(plan.channels.is_empty());
    assert_eq!(plan.dropped[0].reason, DropReason::EventNotFound);
    assert_eq!(plan.dropped[0].stream_name.as_deref(), Some("Game"));
}

#[test]
fn the_plan_is_deterministic_for_the_same_input() {
    let event = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    let build = || input(vec![event.clone()], vec![stream("m3u:2", "e1", "B"), stream("m3u:1", "e1", "A")], settings());
    let first = plan_channels(build());
    let second = plan_channels(build());
    assert_eq!(first, second);
}

#[test]
fn a_rescheduled_event_moved_later_keeps_its_channel_with_the_new_delete_time() {
    let mut settings = settings();
    settings.timing.delete = DeleteTiming::AfterEvent;
    settings.timing.post_buffer_minutes = 60;
    settings.numbering.stability = StabilityMode::Strict;
    let event = make_event("e1", "nfl", "football", NOW + 25 * 3600);
    let window = timing::lifecycle_window(&event, None, None, &settings.timing);
    assert!(window.delete_at_unix.is_some_and(|delete_at| delete_at > NOW), "the new window is still ahead");
    let mut plan_input = input(vec![event], vec![], settings);
    plan_input.last_reset_unix = Some(NOW);
    plan_input.previous = vec![PreviousChannel {
        id: "matchday-event-e1".to_string(),
        event_id: "e1".to_string(),
        number: Some(101),
        locked: true,
        members: vec![PreviousMember { input: String::new(), stream_key: "m3u:old".to_string() }],
        create_at_unix: Some(NOW - 3600),
        end_at_unix: Some(NOW + 3600),
        delete_at_unix: Some(NOW - 60),
        ..PreviousChannel::default()
    }];
    let plan = plan_channels(plan_input);
    assert_eq!(plan.ids(), vec!["matchday-event-e1"]);
    assert_eq!(plan.channels[0].delete_at_unix, window.delete_at_unix, "the recomputed delete time wins");
    assert_eq!(plan.channels[0].end_at_unix, window.end_at_unix);
    assert_eq!(plan.channels[0].create_at_unix, window.create_at_unix);
    assert!(plan.removed.is_empty());
}

#[test]
fn a_rescheduled_event_moved_earlier_is_removed_at_the_new_delete_time() {
    let mut settings = settings();
    settings.timing.delete = DeleteTiming::AfterEvent;
    settings.timing.post_buffer_minutes = 60;
    let event = make_event("e1", "mlb", "baseball", NOW - 30 * 3600);
    let window = timing::lifecycle_window(&event, None, None, &settings.timing);
    assert!(window.delete_at_unix.is_some_and(|delete_at| delete_at < NOW), "the new window is past");
    let mut plan_input = input(vec![event], vec![], settings);
    plan_input.previous = vec![PreviousChannel {
        id: "matchday-event-e1".to_string(),
        event_id: "e1".to_string(),
        number: Some(101),
        locked: true,
        create_at_unix: Some(NOW - 40 * 3600),
        end_at_unix: Some(NOW - 29 * 3600),
        delete_at_unix: Some(NOW + 10 * 3600),
        ..PreviousChannel::default()
    }];
    let plan = plan_channels(plan_input);
    assert!(plan.channels.is_empty(), "the stale stored delete time must not keep the channel");
    assert_eq!(
        plan.removed,
        vec![RemovedChannel {
            id: "matchday-event-e1".to_string(),
            number: Some(101),
            reason: RemovalReason::EventPast,
        }]
    );
}

#[test]
fn labels_that_slugify_alike_merge_into_one_channel() {
    let event = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    let mut first = stream("m3u:1", "e1", "Game feed");
    first.keyword = Some("4K HDR".to_string());
    let mut second = stream("m3u:2", "e1", "Game feed backup");
    second.keyword = Some("4k-hdr".to_string());
    let plan = plan_channels(input(vec![event], vec![first, second], settings()));
    assert_eq!(plan.channels.len(), 1, "one id, one channel: {:?}", plan.ids());
    let channel = &plan.channels[0];
    assert_eq!(channel.id, "matchday-event-e1-4k-hdr");
    assert_eq!(
        channel.members.iter().map(|member| member.stream_key.as_str()).collect::<Vec<_>>(),
        vec!["m3u:1", "m3u:2"],
        "the members of the merged channel are kept"
    );
}

#[test]
fn a_label_with_no_ascii_alphanumerics_gets_a_stable_discriminator() {
    let event = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    let mut keyworded = stream("m3u:2", "e1", "Game feed");
    keyworded.keyword = Some("日本語".to_string());
    let plan = plan_channels(input(vec![event], vec![stream("m3u:1", "e1", "Game"), keyworded], settings()));
    assert_eq!(plan.ids(), vec!["matchday-event-e1", "matchday-event-e1-77710aed"]);
    assert_eq!(plan.channels[0].number, Some(101));
    assert_eq!(plan.channels[1].number, Some(102));
}

#[test]
fn an_armed_relayout_regrids_sticky_numbers_on_the_next_run() {
    let mut settings = settings();
    settings.numbering.stability = StabilityMode::Gap;
    settings.numbering.gap_size = 5;
    let event = make_event("e1", "nfl", "football", IN_TWO_HOURS);
    let mut plan_input = input(vec![event], vec![], settings);
    plan_input.last_reset_unix = Some(NOW);
    plan_input.previous = vec![PreviousChannel {
        id: "matchday-event-e1".to_string(),
        event_id: "e1".to_string(),
        number: Some(105),
        locked: true,
        members: vec![PreviousMember { input: String::new(), stream_key: "m3u:old".to_string() }],
        ..PreviousChannel::default()
    }];

    let unchanged = plan_channels(plan_input.clone());
    assert_eq!(unchanged.channels[0].number, Some(105), "a sticky number stays without a re-layout");
    assert!(!unchanged.numbering.reset);

    let mut armed_input = plan_input;
    armed_input.relayout_pending = true;
    let regridded = plan_channels(armed_input);
    assert_eq!(regridded.channels[0].number, Some(101), "the armed re-layout re-grids by priority");
    assert!(regridded.numbering.reset);
}
