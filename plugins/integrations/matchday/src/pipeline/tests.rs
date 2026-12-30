//! End-to-end tests of the hook bodies against the SDK mock host.

use super::{
    loaded::{on_playlist_loaded, on_playlist_loaded_batch, on_playlist_loaded_batch_with_limits},
    reconcile::reconcile,
    INVENTORY_BUDGET_SECS,
};
use crate::{
    cache,
    lifecycle::identity::EVENT_TVG_PREFIX,
    logos,
    model::{Event, RacingSession, Status, StatusState, Team},
    state::{inventory, matches, matches::MatchCategory},
    Settings,
};
use tuliprox_plugin_sdk::{mock, prelude::*};

/// One `playlist.loaded` call position.
fn batch(pass: u64, index: u32, count: u32) -> LoadedBatch { LoadedBatch { pass, index, count } }

/// 2026-11-29T12:00Z, a Sunday.
const NOW: i64 = 1_795_953_600;
const DAY: i64 = 20261129;
const HOME: &str = "Kansas City Chiefs";
const AWAY: &str = "Detroit Lions";

fn team(id: &str, name: &str, abbreviation: &str) -> Team {
    Team {
        id: id.to_string(),
        provider: "espn".to_string(),
        name: name.to_string(),
        short_name: name.to_string(),
        abbreviation: abbreviation.to_string(),
        league: "nfl".to_string(),
        sport: "football".to_string(),
        ..Team::default()
    }
}

fn event(id: &str, start_unix: i64) -> Event {
    Event {
        id: id.to_string(),
        league: "nfl".to_string(),
        sport: "football".to_string(),
        name: format!("{AWAY} at {HOME}"),
        short_name: "DET @ KC".to_string(),
        start_unix,
        home: team("12", HOME, "KC"),
        away: team("8", AWAY, "DET"),
        status: Status { state: StatusState::Scheduled, detail: None, period: None, clock: None },
        ..Event::default()
    }
}

fn seed_event(start_unix: i64) {
    cache::store("nfl", DAY, &[event("evt-1", start_unix)], cache::TTL_TODAY_SECS).expect("the day is cached");
}

fn channel(handle: u32, id: &str, name: &str, group: &str, item_type: ItemType) -> Channel {
    Channel {
        handle,
        name: name.to_string(),
        title: String::new(),
        group: group.to_string(),
        url: format!("https://provider.example/{id}.ts"),
        epg_id: None,
        logo: String::new(),
        chno: None,
        item_type,
        cluster: Cluster::Live,
        input_name: "Provider A".to_string(),
        input_stream_id: id.to_string(),
        extra: Vec::new(),
    }
}

fn settings(json: &str) -> Settings { Settings::parse(json).expect("the test settings parse") }

fn base_settings(extra: &str) -> Settings {
    let extra = if extra.trim().is_empty() { String::new() } else { format!(",{extra}") };
    settings(&format!(
        r#"{{
            "leagues":["nfl"],
            "timezone":"UTC",
            "days_ahead":3,
            "sources":[{{"input":"Provider A","groups":["^Sports$"]}}],
            "lifecycle":{{"create":"before_event","pre_buffer_minutes":60,"delete":"after_event","post_buffer_minutes":60}}{extra}
        }}"#
    ))
}

fn request(name: &str) -> ManagedChannelRequest {
    ManagedChannelRequest {
        kind: DestinationKind::Target,
        name: name.to_string(),
        point: InsertionPoint::AfterFilter,
        inputs: vec!["Provider A".to_string()],
    }
}

fn two_streams() -> Vec<Channel> {
    vec![
        channel(0, "10", &format!("{AWAY} at {HOME}"), "Sports", ItemType::Live),
        channel(1, "11", &format!("{AWAY} at {HOME} 4K"), "Sports", ItemType::LiveHls),
    ]
}

#[test]
fn the_loaded_hook_stores_only_the_configured_group_of_the_configured_input() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");

    let channels = vec![
        channel(0, "10", &format!("{AWAY} at {HOME}"), "Sports", ItemType::Live),
        channel(1, "12", &format!("{AWAY} at {HOME}"), "News", ItemType::Live),
        channel(2, "13", &format!("{AWAY} at {HOME}"), "Sports", ItemType::Video),
    ];
    let changes = on_playlist_loaded(&settings, "Provider A", &channels).expect("the hook succeeds");
    assert!(changes.is_empty(), "the hook leaves the playlist unchanged");

    let stored = inventory::load("Provider A").expect("the inventory reads").expect("the inventory exists");
    assert_eq!(stored.len(), 1, "only the live channel of the configured group is kept");
    assert_eq!(stored[0].stream_key, "10");
    assert_eq!(stored[0].name, format!("{AWAY} at {HOME}"));
    assert_eq!(stored[0].group, "Sports");
    assert_eq!(stored[0].url, "https://provider.example/10.ts");
    assert_eq!(stored[0].provider_stream_id, "10");
    assert_eq!(stored[0].input, "Provider A");

    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report.streams.len(), 1);
    assert_eq!(report.streams[0].stream_key, "10");
    assert_eq!(report.streams[0].category, MatchCategory::Matched);
    assert_eq!(report.streams[0].event_id.as_deref(), Some("evt-1"));

    // An input with no configured source is left alone.
    on_playlist_loaded(&settings, "Provider B", &channels).expect("the hook succeeds");
    assert_eq!(inventory::load("Provider B").expect("the inventory reads"), None);
    assert_eq!(matches::load("Provider B").expect("the report reads"), None);
    assert!(mock::logs().iter().all(|line| !line.message.contains("Provider B")));
}

#[test]
fn reconcile_renders_one_numbered_channel_with_its_event_programme_and_filler() {
    mock::reset();
    mock::set_now(NOW);
    let start = NOW + 1800;
    seed_event(start);
    let settings = base_settings("");
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");

    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "best_only keeps one channel");
    assert!(result.guide_channels.is_empty());
    let channel = &result.channels[0];
    assert_eq!(channel.id, format!("{EVENT_TVG_PREFIX}evt-1"));
    assert_eq!(channel.source_input, "Provider A");
    assert_eq!(channel.failover_group, None);
    assert_eq!(channel.value.name, "NFL | DET/KC");
    assert_eq!(channel.value.group, "Football | NFL");
    assert_eq!(channel.value.url, "https://provider.example/10.ts");
    assert_eq!(channel.value.epg_id.as_deref(), Some("matchday-event-evt-1"));
    assert_eq!(channel.value.chno, Some(101));
    assert_eq!(channel.value.item_type, ItemType::Live);
    assert_eq!(channel.value.cluster, Cluster::Live);

    let event_id = format!("{EVENT_TVG_PREFIX}evt-1");
    let programme = result.programmes.first().expect("the event programme exists");
    assert_eq!(programme.channel, event_id);
    assert_eq!(programme.title.as_deref(), Some("NFL Football"));
    assert_eq!(programme.start, start);
    assert_eq!(programme.stop, start + 3 * 3600 + 1800, "football runs 3.5 hours");
    assert_eq!(programme.sub_title.as_deref(), Some("Detroit Lions at Kansas City Chiefs"));
    assert_eq!(programme.categories.first().map(|category| category.value.as_str()), Some("Sports"));
    assert!(result.programmes.iter().all(|programme| programme.channel == event_id));
    assert!(result.programmes.iter().all(|programme| programme.stop > programme.start));
    assert!(result.programmes.len() > 1, "pregame filler follows the event programme");
    assert!(result.programmes.iter().skip(1).all(|programme| !programme.is_live));
    assert!(result.programmes.iter().all(|programme| programme.start >= start - 3600));
    assert!(result.programmes.iter().all(|programme| programme.stop <= start + 3 * 3600 + 1800 + 3600));

    // The plan is stored for the next run, with its number and members.
    let state = crate::state::plans::load("target", "Main TV").expect("the plan reads").expect("the plan exists");
    assert_eq!(state.channels.len(), 1);
    assert_eq!(state.channels[0].id, event_id);
    assert_eq!(state.channels[0].number, Some(101));
    assert_eq!(state.channels[0].members.len(), 2);
}

#[test]
fn the_logo_candidates_cover_the_assigned_template_art() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings(
        r#""templates":{
            "assignments":[{"template":"Custom","leagues":["nfl"]}],
            "items":[{
                "name":"Custom",
                "template_type":"event",
                "program_art_url":"https://art.example/{league_id}/cover.png",
                "event_channel_logo_url":"https://art.example/{league_id}/logo.png"
            }]
        }"#,
    );
    let urls = logos::candidates(&settings);
    assert!(urls.iter().any(|url| url == "https://art.example/nfl/cover.png"), "{urls:?}");
    assert!(urls.iter().any(|url| url == "https://art.example/nfl/logo.png"), "{urls:?}");
}

#[test]
fn a_segment_channel_renders_its_own_session_start() {
    let mut racing = event("evt-raceday", NOW + 1800);
    racing.sessions = vec![
        RacingSession {
            code: "fp1".to_string(),
            name: "Practice 1".to_string(),
            start_unix: NOW + 3600,
            ..RacingSession::default()
        },
        RacingSession {
            code: "qualifying".to_string(),
            name: "Qualifying".to_string(),
            start_unix: NOW + 4 * 3600,
            ..RacingSession::default()
        },
        RacingSession {
            code: "race".to_string(),
            name: "Race".to_string(),
            start_unix: NOW + 7 * 3600,
            ..RacingSession::default()
        },
    ];

    let (_, game) = super::event_context(&racing, true, Some("race"));
    assert_eq!(game.event.as_ref().map(|event| event.start_unix), Some(NOW + 7 * 3600));
    let settings = crate::templates::context::RenderSettings::default();
    let rendered = crate::templates::variables::datetime::game_time(
        &crate::templates::context::TemplateContext::empty(),
        Some(&game),
        &settings,
    );
    assert_eq!(rendered, "7:00 PM UTC");

    let (_, event_channel) = super::event_context(&racing, true, None);
    assert_eq!(event_channel.event.as_ref().map(|event| event.start_unix), Some(NOW + 1800));
}

#[test]
fn the_event_context_carries_the_card_segment() {
    let (context, game) = super::event_context(&event("evt-1", NOW + 1800), true, Some("main-card"));
    assert_eq!(game.card_segment.as_deref(), Some("main-card"));
    assert_eq!(context.game_context.and_then(|game| game.card_segment).as_deref(), Some("main-card"));
    assert!(context.team.is_some());
    assert!(context.feed_team.is_none(), "the feed team is assigned by the renderer");
}

#[test]
fn reconcile_publishes_the_logos_of_the_kv_mapping() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings(r#""templates":{"art_base_url":"https://art.example"}"#);
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");

    let first = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    let logo = first.channels[0].value.logo.clone();
    assert!(!logo.is_empty(), "the event template renders a channel logo");
    let icon = first.programmes[0].icon.clone().expect("the event programme carries art");
    assert_ne!(icon, logo);

    // An empty mapping leaves every URL as it was rendered.
    let unmapped = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(unmapped.channels[0].value.logo, logo);
    assert_eq!(unmapped.programmes[0].icon.as_deref(), Some(icon.as_str()));

    // A stored mapping replaces the channel logo, the programme icons and the
    // filler art; an unmapped URL keeps its upstream value.
    let map = logos::LogoMap::from_pairs([
        (logo.clone(), "/cache/channel.png".to_string()),
        (icon.clone(), "/cache/event.png".to_string()),
    ]);
    map.store().expect("the map stores");
    let mapped = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(mapped.channels[0].value.logo, "/cache/channel.png");
    assert_eq!(mapped.programmes[0].icon.as_deref(), Some("/cache/event.png"));
    assert!(mapped.programmes.iter().skip(1).all(|programme| programme.icon.as_deref() == Some("/cache/event.png")));

    let partial = logos::LogoMap::from_pairs([(icon.clone(), "/cache/event.png".to_string())]);
    partial.store().expect("the map stores");
    let partial = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(partial.channels[0].value.logo, logo, "a logo missing from the map keeps its upstream URL");

    // The switch turns the rewrite off without touching the mapping.
    let off = base_settings(r#""cache_logos":false,"templates":{"art_base_url":"https://art.example"}"#);
    let off = reconcile(&off, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(off.channels[0].value.logo, logo);
    assert_eq!(off.programmes[0].icon.as_deref(), Some(icon.as_str()));
}

#[test]
fn failover_returns_every_stream_with_a_shared_group_key() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings(r#""fallback_streams":"failover""#);
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");

    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 2);
    assert_eq!(result.channels[0].id, "matchday-event-evt-1#0");
    assert_eq!(result.channels[1].id, "matchday-event-evt-1#1");
    assert_eq!(result.channels[0].failover_group.as_deref(), Some("matchday-event-evt-1"));
    assert_eq!(result.channels[1].failover_group.as_deref(), Some("matchday-event-evt-1"));
    assert_eq!(result.channels[0].value.chno, Some(101), "the first member keeps the plan number");
    assert_eq!(result.channels[1].value.chno, None);
    assert_eq!(result.channels[0].value.epg_id.as_deref(), Some("matchday-event-evt-1"));
    assert_eq!(result.channels[1].value.epg_id.as_deref(), Some("matchday-event-evt-1"));
    assert_eq!(result.channels[0].value.url, "https://provider.example/10.ts");
    assert_eq!(result.channels[1].value.url, "https://provider.example/11.ts");
    assert!(result.programmes.iter().all(|programme| programme.channel == "matchday-event-evt-1"));
}

#[test]
fn an_event_before_its_create_window_has_no_channel() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 2 * 3600);
    let settings = base_settings("");
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");

    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert!(result.channels.is_empty(), "the create window opens in an hour");
    assert!(result.programmes.is_empty());
}

#[test]
fn an_event_past_its_delete_time_is_removed() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW - 6 * 3600);
    let settings = base_settings("");
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");

    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert!(result.channels.is_empty(), "the event ended two and a half hours ago");
}

#[test]
fn a_live_channel_keeps_its_vanished_stream_until_the_event_ends() {
    mock::reset();
    mock::set_now(NOW);
    let start = NOW - 1800;
    seed_event(start);
    let settings = base_settings("");
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");
    let first = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(first.channels.len(), 1);
    assert_eq!(first.channels[0].value.url, "https://provider.example/10.ts");

    // The provider drops the stream while the event is live.
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 1), &[]).expect("the hook succeeds");
    let kept = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(kept.channels.len(), 1, "the channel is kept alive");
    assert_eq!(kept.channels[0].value.url, "https://provider.example/10.ts", "the URL comes from the last plan");
    assert_eq!(kept.channels[0].value.chno, Some(101));
}

#[test]
fn a_correction_pins_a_stream_to_an_event_or_keeps_it_out() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let mut channels = two_streams();
    // A stream whose name matches nothing.
    channels.push(channel(2, "20", "Random Sports Feed", "Sports", ItemType::Live));
    on_playlist_loaded(&settings, "Provider A", &channels).expect("the hook succeeds");

    crate::state::user::set_correction("Provider A", "20", Some("evt-1")).expect("the correction is stored");
    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "the pinned stream folds into the same event channel");
    assert_eq!(result.channels[0].value.url, "https://provider.example/10.ts");

    crate::state::user::set_correction("Provider A", "10", Some("ignore")).expect("the correction is stored");
    crate::state::user::set_correction("Provider A", "11", Some("ignore")).expect("the correction is stored");
    crate::state::user::delete_correction("Provider A", "20").expect("the correction is deleted");
    // A fresh binding has no previous plan whose keep-alive would retain the channel.
    let ignored = reconcile(&settings, &request("Ignored TV")).expect("the reconcile succeeds");
    assert!(ignored.channels.is_empty(), "every stream of the event is ignored");
}

// ---------------------------------------------------------------------------
// Cache validity, rotation and the inventory
// ---------------------------------------------------------------------------

#[test]
fn a_failure_against_missing_schedules_is_not_cached_and_a_refresh_makes_it_match() {
    use crate::state::match_cache;

    mock::reset();
    mock::set_now(NOW);
    let settings = base_settings("");
    let channels = vec![channel(0, "10", &format!("{AWAY} at {HOME}"), "Sports", ItemType::Live)];

    // No league day is cached: the pool is missing, so the failure is evidence
    // about nothing and must not be remembered.
    on_playlist_loaded_batch(&settings, "Provider A", batch(1, 0, 1), &channels).expect("the hook succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report.streams.len(), 1);
    assert_eq!(report.streams[0].category, MatchCategory::Failed);
    assert_eq!(match_cache::load("Provider A").expect("the cache reads").len(), 0, "no failure is cached");

    // The refresh task caches the day; the next pass matches the same stream.
    seed_event(NOW + 1800);
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 1), &channels).expect("the hook succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report.streams[0].category, MatchCategory::Matched);
    assert_eq!(report.streams[0].event_id.as_deref(), Some("evt-1"));
}

#[test]
fn a_failure_against_a_cached_but_empty_day_is_remembered() {
    use crate::state::match_cache;

    mock::reset();
    mock::set_now(NOW);
    let settings = base_settings("");
    for day in super::window_days(&settings, &chrono_tz::UTC, NOW) {
        cache::store("nfl", day, &[], cache::TTL_SCHEDULE_SECS).expect("the empty day is cached");
    }
    let channels = vec![channel(0, "10", &format!("{AWAY} at {HOME}"), "Sports", ItemType::Live)];
    on_playlist_loaded(&settings, "Provider A", &channels).expect("the hook succeeds");
    assert_eq!(match_cache::load("Provider A").expect("the cache reads").len(), 1, "the day is cached and empty");
}

fn report_keys(report: &crate::state::matches::MatchReport) -> Vec<String> {
    report.streams.iter().map(|record| record.stream_key.clone()).collect()
}

fn feed(index: u32) -> Channel {
    channel(index, &format!("{}", 10 + index), &format!("Feed {index}"), "Sports", ItemType::Live)
}

fn inventory_keys(input: &str) -> Vec<String> {
    inventory::load(input)
        .expect("the inventory reads")
        .expect("the inventory exists")
        .into_iter()
        .map(|stream| stream.stream_key)
        .collect()
}

#[test]
fn a_pass_without_calls_stores_nothing() {
    mock::reset();
    mock::set_now(NOW);
    let settings = base_settings("");
    on_playlist_loaded_batch(&settings, "Provider A", batch(1, 0, 0), &two_streams()).expect("the hook succeeds");
    assert_eq!(inventory::load("Provider A").expect("the inventory reads"), None);
    assert_eq!(matches::load("Provider A").expect("the report reads"), None);
    assert_eq!(crate::state::registry::input_generation("Provider A").expect("the counter reads"), 0);
}

#[test]
fn a_failed_call_prunes_nothing() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let all: Vec<Channel> = (0..5).map(feed).collect();
    on_playlist_loaded_batch(&settings, "Provider A", batch(1, 0, 1), &all).expect("the first pass succeeds");
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 2), &[all[0].clone(), all[1].clone()])
        .expect("batch 0 succeeds");
    assert_eq!(inventory_keys("Provider A"), ["10", "11", "12", "13", "14"], "an incomplete pass prunes nothing");

    // The completing call of pass 2 fails on an unavailable KV store.
    let before = mock::kv_snapshot();
    mock::set_kv_unavailable("the store is gone");
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 1, 2), &[all[2].clone(), all[4].clone()])
        .expect_err("the store is unavailable");
    assert_eq!(mock::kv_snapshot(), before, "a failed call leaves the inventory and the report untouched");
}

#[test]
fn a_batch_whose_scan_stopped_at_its_budget_completes_no_pass() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let all: Vec<Channel> = (0..5).map(feed).collect();
    on_playlist_loaded_batch(&settings, "Provider A", batch(1, 0, 1), &all).expect("the first pass succeeds");

    // A scan budget below one whole second allows no scan at all: the scan stops
    // before its first channel, so the pass cannot claim it saw its streams.
    on_playlist_loaded_batch_with_limits(&settings, "Provider A", batch(2, 0, 1), &[all[0].clone()], 4, 4, -1)
        .expect("the hook succeeds");

    assert_eq!(inventory_keys("Provider A"), ["10", "11", "12", "13", "14"], "an aborted scan prunes nothing");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report_keys(&report), ["10", "11", "12", "13", "14"]);
}

#[test]
fn a_zero_scan_budget_still_gives_the_scan_its_first_second() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let all: Vec<Channel> = (0..5).map(feed).collect();
    on_playlist_loaded_batch(&settings, "Provider A", batch(1, 0, 1), &all).expect("the first pass succeeds");

    // Stream "14" left the source. The scan budget of a whole-second clock is
    // exclusive, so a budget of 0 still scans the batch it was given.
    let kept: Vec<Channel> = (0..4).map(feed).collect();
    on_playlist_loaded_batch_with_limits(&settings, "Provider A", batch(2, 0, 1), &kept, 4, 4, 0)
        .expect("the hook succeeds");

    assert_eq!(inventory_keys("Provider A"), ["10", "11", "12", "13"], "a scanned batch completes the pass");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report_keys(&report), ["10", "11", "12", "13"]);
}

#[test]
fn a_repeated_batch_call_changes_nothing() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let channels: Vec<Channel> = (0..3).map(feed).collect();

    on_playlist_loaded_batch(&settings, "Provider A", batch(9, 0, 2), &channels[0..2]).expect("batch 0 succeeds");
    let first = mock::kv_snapshot();
    on_playlist_loaded_batch(&settings, "Provider A", batch(9, 0, 2), &channels[0..2])
        .expect("the retried batch succeeds");
    assert_eq!(mock::kv_snapshot(), first, "a retried batch leaves the same state");

    on_playlist_loaded_batch(&settings, "Provider A", batch(9, 1, 2), &channels[2..3]).expect("batch 1 succeeds");
    assert_eq!(inventory_keys("Provider A"), ["10", "11", "12"]);
    assert_eq!(
        crate::state::registry::input_generation("Provider A").expect("the counter reads"),
        1,
        "a retried batch does not advance the generation again"
    );
}

#[test]
fn one_pass_keeps_every_stream_of_all_its_batches() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let channels: Vec<Channel> = (0..5).map(feed).collect();

    on_playlist_loaded_batch(&settings, "Provider A", batch(1, 0, 3), &channels[0..2]).expect("batch 0 succeeds");
    assert_eq!(inventory_keys("Provider A"), ["10", "11"], "an incomplete pass still shows its first batch");
    on_playlist_loaded_batch(&settings, "Provider A", batch(1, 1, 3), &channels[2..4]).expect("batch 1 succeeds");
    assert_eq!(inventory_keys("Provider A"), ["10", "11", "12", "13"]);
    on_playlist_loaded_batch(&settings, "Provider A", batch(1, 2, 3), &channels[4..5]).expect("batch 2 succeeds");

    assert_eq!(inventory_keys("Provider A"), ["10", "11", "12", "13", "14"]);
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report_keys(&report), ["10", "11", "12", "13", "14"]);
    assert!(report.streams.iter().all(|record| record.last_pass == 1));
}

#[test]
fn a_stream_the_next_pass_no_longer_sees_is_pruned_at_its_last_batch() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let all: Vec<Channel> = (0..5).map(feed).collect();
    on_playlist_loaded_batch(&settings, "Provider A", batch(1, 0, 1), &all).expect("the first pass succeeds");

    // Pass 2 has two batches and does not carry stream "13".
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 2), &[all[0].clone(), all[1].clone()])
        .expect("batch 0 succeeds");
    assert_eq!(inventory_keys("Provider A").len(), 5, "an incomplete pass prunes nothing");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert!(
        report_keys(&report).iter().any(|key| key == "13"),
        "the row of an absent stream survives until the pass completes"
    );

    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 1, 2), &[all[2].clone(), all[4].clone()])
        .expect("batch 1 succeeds");
    assert_eq!(inventory_keys("Provider A"), ["10", "11", "12", "14"], "the complete pass drops the unseen stream");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report_keys(&report), ["10", "11", "12", "14"]);
    assert!(report.streams.iter().all(|record| record.last_pass == 2));
}

#[test]
fn a_pass_cut_by_its_match_bound_keeps_the_rows_of_the_streams_it_did_not_examine() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let all: Vec<Channel> = (0..5).map(feed).collect();
    on_playlist_loaded_batch(&settings, "Provider A", batch(1, 0, 1), &all).expect("the first pass succeeds");

    // Pass 2 has two batches: the first examines both of its streams, the second
    // is cut after one. Stream "14" left the source; stream "13" is still in the
    // inventory but was not examined in this pass.
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 2), &[all[0].clone(), all[1].clone()])
        .expect("batch 0 succeeds");
    on_playlist_loaded_batch_with_limits(
        &settings,
        "Provider A",
        batch(2, 1, 2),
        &[all[2].clone(), all[3].clone()],
        1,
        4,
        INVENTORY_BUDGET_SECS,
    )
    .expect("the completing batch succeeds");

    assert_eq!(inventory_keys("Provider A"), ["10", "11", "12", "13"]);
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report_keys(&report), ["10", "11", "12", "13"], "the unexamined stream keeps its row");
    let row = report.streams.iter().find(|record| record.stream_key == "13").expect("stream 13 has a row");
    assert_eq!(row.last_pass, 1, "the row is the earlier pass's row");
    assert!(!report.streams.iter().any(|record| record.stream_key == "14"), "the stream that left is dropped");
}

#[test]
fn a_pass_whose_second_batch_never_arrives_prunes_nothing() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let all: Vec<Channel> = (0..5).map(feed).collect();
    on_playlist_loaded_batch(&settings, "Provider A", batch(1, 0, 1), &all).expect("the first pass succeeds");

    // The host aborts pass 2 after its first call; the pass never completes.
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 3), &[all[0].clone(), all[1].clone()])
        .expect("batch 0 succeeds");
    assert_eq!(inventory_keys("Provider A"), ["10", "11", "12", "13", "14"]);
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report_keys(&report), ["10", "11", "12", "13", "14"]);
}

#[test]
fn the_match_rotation_continues_where_it_stopped_and_a_complete_pass_prunes() {
    use crate::pipeline::loaded::cursor_key;

    mock::reset();
    mock::set_now(NOW);
    let settings = base_settings("");
    let mut channels: Vec<Channel> = (0..3).map(feed).collect();

    // Pass 1 examines two of the three streams, so the cursor names the third.
    on_playlist_loaded_batch_with_limits(
        &settings,
        "Provider A",
        batch(1, 0, 1),
        &channels,
        2,
        4,
        INVENTORY_BUDGET_SECS,
    )
    .expect("the hook succeeds");
    let first = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report_keys(&first), ["10", "11"], "the first call examines index 0 and 1");
    assert!(mock::kv_snapshot().contains_key(&cursor_key("Provider A", 0)));
    assert_eq!(
        serde_json::from_slice::<usize>(&mock::kv_snapshot()[&cursor_key("Provider A", 0)]).expect("the cursor reads"),
        2
    );

    // Pass 2 starts at the cursor and wraps. Stream "11" was not examined by this
    // pass but is still in the inventory, so it keeps the row pass 1 wrote.
    on_playlist_loaded_batch_with_limits(
        &settings,
        "Provider A",
        batch(2, 0, 1),
        &channels,
        2,
        4,
        INVENTORY_BUDGET_SECS,
    )
    .expect("the hook succeeds");
    let second = matches::load("Provider A").expect("the report reads").expect("the report exists");
    let rows: Vec<(&str, u64)> =
        second.streams.iter().map(|record| (record.stream_key.as_str(), record.last_pass)).collect();
    assert_eq!(
        rows,
        [("10", 2), ("11", 1), ("12", 2)],
        "the second pass starts at the cursor and wraps; the unexamined stream keeps its earlier row"
    );

    // A stream that leaves the source leaves the inventory and the report.
    channels.retain(|channel| channel.input_stream_id == "10");
    on_playlist_loaded_batch_with_limits(
        &settings,
        "Provider A",
        batch(3, 0, 1),
        &channels,
        2,
        4,
        INVENTORY_BUDGET_SECS,
    )
    .expect("the hook succeeds");
    let third = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report_keys(&third), ["10"], "the record of a stream that left the inventory is dropped");
    assert_eq!(inventory_keys("Provider A"), ["10"]);
}

#[test]
fn a_small_later_batch_keeps_the_rotation_of_an_earlier_one() {
    use crate::pipeline::loaded::cursor_key;

    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let wide: Vec<Channel> = (0..5).map(feed).collect();
    let narrow: Vec<Channel> = vec![feed(5)];

    // Pass 1 has two batches: the first is cut after two of its five streams, the
    // second holds a single stream and examines it whole.
    on_playlist_loaded_batch_with_limits(&settings, "Provider A", batch(1, 0, 2), &wide, 2, 4, INVENTORY_BUDGET_SECS)
        .expect("batch 0 succeeds");
    on_playlist_loaded_batch_with_limits(&settings, "Provider A", batch(1, 1, 2), &narrow, 2, 4, INVENTORY_BUDGET_SECS)
        .expect("batch 1 succeeds");
    assert_eq!(
        serde_json::from_slice::<usize>(&mock::kv_snapshot()[&cursor_key("Provider A", 0)]).expect("the cursor reads"),
        2,
        "the small batch leaves the cut batch's cursor alone"
    );
    assert!(
        !mock::kv_snapshot().contains_key(&cursor_key("Provider A", 1)),
        "a batch that examined its whole inventory keeps no cursor"
    );

    // Pass 2's first batch resumes at that cursor instead of starting over.
    on_playlist_loaded_batch_with_limits(&settings, "Provider A", batch(2, 0, 2), &wide, 2, 4, INVENTORY_BUDGET_SECS)
        .expect("batch 0 succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    let rows: Vec<(&str, u64)> =
        report.streams.iter().map(|record| (record.stream_key.as_str(), record.last_pass)).collect();
    assert_eq!(
        rows,
        [("10", 1), ("11", 1), ("12", 2), ("13", 2), ("15", 1)],
        "the second pass examines the streams its first pass left out"
    );
}

#[test]
fn an_empty_non_final_batch_leaves_the_report_alone() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let all: Vec<Channel> = (0..3).map(feed).collect();
    on_playlist_loaded_batch(&settings, "Provider A", batch(1, 0, 1), &all).expect("the first pass succeeds");
    let before = matches::load("Provider A").expect("the report reads").expect("the report exists");
    mock::advance(600);

    // Pass 2 has two batches; the first holds a channel of another group.
    let news = channel(9, "99", "News at noon", "News", ItemType::Live);
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 2), &[news]).expect("the empty batch succeeds");

    let after = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(after.generated_at, before.generated_at, "an empty batch rewrites no report");
    assert_eq!(report_keys(&after), report_keys(&before));
    assert_eq!(inventory_keys("Provider A"), ["10", "11", "12"], "and prunes nothing");
}

#[test]
fn two_passes_advance_the_input_generation_by_two_and_batches_do_not() {
    use crate::state::registry;

    mock::reset();
    mock::set_now(NOW);
    let settings = base_settings("");
    seed_event(NOW + 1800);
    let channels: Vec<Channel> = (0..5).map(feed).collect();
    assert_eq!(registry::input_generation("Provider A").expect("the counter reads"), 0);

    for (index, slice) in [(0u32, 0usize..2usize), (1, 2..4), (2, 4..5)] {
        on_playlist_loaded_batch(&settings, "Provider A", batch(1, index, 3), &channels[slice])
            .expect("a batch succeeds");
    }
    assert_eq!(registry::input_generation("Provider A").expect("the counter reads"), 1, "three batches of one pass");
    assert_eq!(registry::input_generation("Provider B").expect("another input reads"), 0, "another input is unchanged");

    for (index, slice) in [(0u32, 0usize..2usize), (1, 2..4), (2, 4..5)] {
        on_playlist_loaded_batch(&settings, "Provider A", batch(2, index, 3), &channels[slice])
            .expect("a batch succeeds");
    }
    assert_eq!(registry::input_generation("Provider A").expect("the counter reads"), 2, "two passes advance by two");
    assert_eq!(registry::input_generation("Provider B").expect("another input reads"), 0);
}

#[test]
fn a_failed_cache_entry_survives_one_more_pass_of_many_batches() {
    use crate::{
        matching::result::FailedReason,
        state::{match_cache, registry},
    };

    mock::reset();
    mock::set_now(NOW);
    let settings = base_settings("");
    seed_event(NOW + 1800);
    let channels: Vec<Channel> = (0..6).map(feed).collect();

    // The first pass stores the settings fingerprint the caches are written under.
    for (index, slice) in [(0u32, 0usize..3usize), (1, 3..6)] {
        on_playlist_loaded_batch(&settings, "Provider A", batch(1, index, 2), &channels[slice])
            .expect("a batch succeeds");
    }
    assert_eq!(registry::input_generation("Provider A").expect("the counter reads"), 1);
    // A remembered failure that no stream of this test refreshes.
    let mut cache = match_cache::load("Provider A").expect("the cache reads");
    cache.set_failed("fp-failed", FailedReason::NoEventFound, None, 1, "schedule-1");
    match_cache::save("Provider A", &cache).expect("the cache stores");

    // PURGE_FAILED_AFTER_GENERATIONS is 2: one more pass is the horizon minus one.
    for (index, slice) in [(0u32, 0usize..2usize), (1, 2..4), (2, 4..6)] {
        on_playlist_loaded_batch(&settings, "Provider A", batch(2, index, 3), &channels[slice])
            .expect("a batch succeeds");
    }
    assert_eq!(registry::input_generation("Provider A").expect("the counter reads"), 2);
    let cache = match_cache::load("Provider A").expect("the cache reads");
    assert!(cache.get("fp-failed").is_some(), "many batches of one pass do not age the entry out");
}

#[test]
fn the_inventory_is_stored_even_when_matching_is_cut() {
    mock::reset();
    mock::set_now(NOW);
    let settings = base_settings("");
    seed_event(NOW + 1800);
    on_playlist_loaded_batch_with_limits(
        &settings,
        "Provider A",
        batch(1, 0, 1),
        &two_streams(),
        0,
        4,
        INVENTORY_BUDGET_SECS,
    )
    .expect("the hook succeeds");

    let stored = inventory::load("Provider A").expect("the inventory reads").expect("the inventory exists");
    assert_eq!(stored.len(), 2, "the snapshot is written before the cut");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert!(report.streams.is_empty(), "no stream was examined");
}

#[test]
fn the_freshest_day_bucket_wins_for_an_event_listed_twice() {
    mock::reset();
    mock::set_now(NOW);
    let settings = base_settings("");
    let mut older = event("evt-1", NOW + 3600);
    older.name = "old copy".to_string();
    let mut newer = event("evt-1", NOW + 3600);
    newer.name = "new copy".to_string();
    cache::store("nfl", 20261128, &[older], cache::TTL_ALL_FINAL_SECS).expect("the older day is cached");
    mock::advance(60);
    cache::store("nfl", 20261129, &[newer], cache::TTL_TODAY_SECS).expect("the newer day is cached");

    let events = super::cached_events(&settings, &["nfl".to_string()], &chrono_tz::UTC, NOW + 60);
    assert_eq!(events.get("evt-1").map(|event| event.name.as_str()), Some("new copy"));
}

/// A racing weekend that starts on Friday and holds its race on Sunday.
fn race_weekend(friday: i64, race_start: i64) -> Event {
    let mut racing = event("evt-raceday", friday);
    racing.league = "f1".to_string();
    racing.sport = "motorsports".to_string();
    racing.name = "Monaco Grand Prix".to_string();
    racing.sessions = vec![RacingSession {
        code: "race".to_string(),
        name: "Grand Prix".to_string(),
        start_unix: race_start,
        ..RacingSession::default()
    }];
    racing
}

#[test]
fn a_segment_channel_spans_its_own_session_window() {
    let session_start = NOW + 7 * 3600;
    let racing = race_weekend(NOW - 2 * 86_400, session_start);
    let settings = base_settings("");
    let lifecycle = settings.lifecycle();
    let renderer = super::Renderer::new(&settings, &lifecycle, chrono_tz::Tz::UTC, NOW);
    let channel = crate::lifecycle::PlannedChannel {
        id: "matchday-event-evt-raceday-race".to_string(),
        event_id: "evt-raceday-race".to_string(),
        segment: Some("race".to_string()),
        keyword: None,
        feed_side: None,
        feed_team_id: None,
        template: None,
        name_inputs: crate::lifecycle::ChannelNameInputs {
            league: "f1".to_string(),
            sport: "motorsports".to_string(),
            ..crate::lifecycle::ChannelNameInputs::default()
        },
        group: "Motorsports | F1".to_string(),
        number: Some(101),
        members: Vec::new(),
        event: racing,
        create_at_unix: NOW,
        end_at_unix: session_start + 3 * 3600,
        delete_at_unix: Some(session_start + 4 * 3600),
        live: false,
        live_pinned: None,
    };

    let programmes = renderer.programmes(&channel, "matchday-event-evt-raceday-race");
    let game = programmes
        .iter()
        .find(|programme| programme.start == session_start)
        .expect("the session programme starts at the session, not at the weekend start");
    assert_eq!(game.stop, session_start + 3 * 3600, "the programme stops at the session's window end");

    let pregame: Vec<&EpgProgrammeV11> =
        programmes.iter().filter(|programme| programme.start < session_start).collect();
    assert!(!pregame.is_empty(), "pregame filler fills the create-to-session window");
    assert_eq!(pregame[0].start, NOW);
    assert_eq!(pregame.last().map(|programme| programme.stop), Some(session_start));
}

/// A planned channel of one fight-card segment.
fn card_channel(
    card: &Event,
    segment: &str,
    create_at_unix: i64,
    end_at_unix: i64,
) -> crate::lifecycle::PlannedChannel {
    crate::lifecycle::PlannedChannel {
        id: format!("matchday-event-{}-{segment}", card.id),
        event_id: format!("{}-{segment}", card.id),
        segment: Some(segment.to_string()),
        keyword: None,
        feed_side: None,
        feed_team_id: None,
        template: None,
        name_inputs: crate::lifecycle::ChannelNameInputs {
            league: card.league.clone(),
            sport: card.sport.clone(),
            ..crate::lifecycle::ChannelNameInputs::default()
        },
        group: "MMA | UFC".to_string(),
        number: Some(101),
        members: Vec::new(),
        event: card.clone(),
        create_at_unix,
        end_at_unix,
        delete_at_unix: Some(end_at_unix + 3600),
        live: false,
        live_pinned: None,
    }
}

/// A card of three segments: early prelims, prelims and the main card.
fn three_segment_card() -> Event {
    let mut card = event("evt-card", NOW + 3600);
    card.league = "ufc".to_string();
    card.sport = "mma".to_string();
    card.segment_times = std::collections::BTreeMap::from([
        ("early_prelims".to_string(), NOW + 3600),
        ("prelims".to_string(), NOW + 3 * 3600),
        ("main_card".to_string(), NOW + 5 * 3600),
    ]);
    card
}

#[test]
fn a_card_segment_channel_spans_from_its_segment_to_the_next() {
    let card = three_segment_card();
    let settings = base_settings("");
    let lifecycle = settings.lifecycle();
    let renderer = super::Renderer::new(&settings, &lifecycle, chrono_tz::Tz::UTC, NOW);
    for (segment, start, stop) in [
        ("early_prelims", NOW + 3600, NOW + 3 * 3600),
        ("prelims", NOW + 3 * 3600, NOW + 5 * 3600),
        ("main_card", NOW + 5 * 3600, NOW + 7 * 3600),
    ] {
        let end = crate::lifecycle::timing::event_end_at(&card, Some(2.0), Some(segment), &lifecycle.timing);
        assert_eq!(end, stop, "the lifecycle window of {segment}");
        let channel = card_channel(&card, segment, NOW, end);
        let channel_id = channel.id.clone();
        let programmes = renderer.programmes(&channel, &channel_id);
        let game: Vec<&EpgProgrammeV11> = programmes.iter().filter(|programme| programme.start == start).collect();
        assert_eq!(game.len(), 1, "{segment} has its event programme");
        assert_eq!(game[0].stop, stop, "the event programme of {segment}");
    }
}

#[test]
fn a_segment_without_room_gets_no_programme_and_no_filler() {
    let card = three_segment_card();
    let settings = base_settings("");
    let lifecycle = settings.lifecycle();
    let renderer = super::Renderer::new(&settings, &lifecycle, chrono_tz::Tz::UTC, NOW);
    let start = NOW + 5 * 3600;
    // A template duration of zero leaves the main-card channel no room at all.
    let end = crate::lifecycle::timing::event_end_at(&card, Some(0.0), Some("main_card"), &lifecycle.timing);
    assert_eq!(end, start);
    let channel = card_channel(&card, "main_card", NOW, end);

    assert!(
        renderer.programmes(&channel, &channel.id).is_empty(),
        "no pregame or postgame filler without the game programme"
    );
}

#[test]
fn a_deleted_correction_stops_publishing_its_event_before_the_next_match_pass() {
    mock::reset();
    mock::set_now(NOW);
    let start = NOW + 1800;
    let mut other = event("evt-2", start + 1800);
    other.league = "mlb".to_string();
    other.sport = "baseball".to_string();
    other.name = "New York Yankees at Boston Red Sox".to_string();
    other.home = team("2", "Boston Red Sox", "BOS");
    other.away = team("10", "New York Yankees", "NYY");
    cache::store("nfl", DAY, &[event("evt-1", start)], cache::TTL_TODAY_SECS).expect("the day is cached");
    cache::store("mlb", DAY, &[other], cache::TTL_TODAY_SECS).expect("the day is cached");
    let settings = settings(
        r#"{
            "leagues":["nfl","mlb"],
            "timezone":"UTC",
            "days_ahead":3,
            "sources":[{"input":"Provider A","groups":["^Sports$"]}],
            "lifecycle":{"create":"before_event","pre_buffer_minutes":60,"delete":"after_event","post_buffer_minutes":60}
        }"#,
    );

    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");
    crate::state::user::set_correction("Provider A", "10", Some("evt-2")).expect("the correction is stored");
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    let corrected = report.streams.iter().find(|record| record.stream_key == "10").expect("the corrected row");
    assert_eq!(corrected.match_method.as_deref(), Some("user_corrected"));
    assert_eq!(corrected.event_id.as_deref(), Some("evt-2"));

    crate::state::user::delete_correction("Provider A", "10").expect("the correction is deleted");
    let result = reconcile(&settings, &request("Stale TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "only the stream that still matches its event publishes");
    assert_eq!(result.channels[0].value.epg_id.as_deref(), Some("matchday-event-evt-1"));
}

fn two_input_settings() -> Settings {
    settings(
        r#"{
            "leagues":["nfl"],
            "timezone":"UTC",
            "days_ahead":3,
            "sources":[{"input":"Provider A","groups":["^Sports$"]},{"input":"Provider B","groups":["^Sports$"]}],
            "lifecycle":{"create":"before_event","pre_buffer_minutes":60,"delete":"after_event","post_buffer_minutes":60}
        }"#,
    )
}

fn stream_of(input: &str, url: &str) -> Vec<Channel> {
    let mut stream = channel(0, "10", &format!("{AWAY} at {HOME}"), "Sports", ItemType::Live);
    stream.input_name = input.to_string();
    stream.url = url.to_string();
    vec![stream]
}

fn both_inputs_request() -> ManagedChannelRequest {
    ManagedChannelRequest {
        kind: DestinationKind::Target,
        name: "Main TV".to_string(),
        point: InsertionPoint::AfterFilter,
        inputs: vec!["Provider A".to_string(), "Provider B".to_string()],
    }
}

#[test]
fn a_correction_of_one_inputs_stream_leaves_the_same_stream_key_of_another_input_alone() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = two_input_settings();
    on_playlist_loaded(&settings, "Provider A", &stream_of("Provider A", "https://a.example/10.ts"))
        .expect("the hook succeeds");
    on_playlist_loaded(&settings, "Provider B", &stream_of("Provider B", "https://b.example/10.ts"))
        .expect("the hook succeeds");

    // Both inputs publish the event while no correction exists.
    let before = reconcile(&settings, &both_inputs_request()).expect("the reconcile succeeds");
    assert_eq!(before.channels.len(), 1);

    // The correction applies at once in reconcile, to input A's stream only.
    crate::state::user::set_correction("Provider A", "10", Some("ignore")).expect("the correction is stored");
    let result = reconcile(&settings, &both_inputs_request()).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "input B's stream `10` still publishes the event");
    assert_eq!(result.channels[0].value.url, "https://b.example/10.ts");

    // The next pass writes the rows: A's is pinned, B's keeps its own verdict.
    let stream_a = stream_of("Provider A", "https://a.example/10.ts");
    let stream_b = stream_of("Provider B", "https://b.example/10.ts");
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 1), &stream_a).expect("the hook succeeds");
    on_playlist_loaded_batch(&settings, "Provider B", batch(2, 0, 1), &stream_b).expect("the hook succeeds");
    let report_a = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report_a.streams[0].match_method.as_deref(), Some("user_corrected"));
    assert_eq!(report_a.streams[0].category, MatchCategory::Filtered);
    let report_b = matches::load("Provider B").expect("the report reads").expect("the report exists");
    assert_ne!(report_b.streams[0].match_method.as_deref(), Some("user_corrected"));
    assert_eq!(report_b.streams[0].category, MatchCategory::Matched);
    assert_eq!(report_b.streams[0].event_id.as_deref(), Some("evt-1"));
}

#[test]
fn the_reconcile_reads_the_data_of_an_input_requested_in_another_spelling() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");

    let mut lower = request("Main TV");
    lower.inputs = vec!["provider a".to_string()];
    let result = reconcile(&settings, &lower).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "the inventory and the report of `Provider A` are found");
    assert_eq!(result.channels[0].value.url, "https://provider.example/10.ts");
}

#[test]
fn a_new_pass_removes_the_cursors_of_batch_indexes_it_no_longer_has() {
    use crate::pipeline::loaded::cursor_key;

    mock::reset();
    mock::set_now(NOW);
    let settings = base_settings("");
    let channels: Vec<Channel> = (0..3).map(feed).collect();
    for index in 0..3 {
        on_playlist_loaded_batch_with_limits(
            &settings,
            "Provider A",
            batch(1, index, 3),
            &channels,
            1,
            4,
            INVENTORY_BUDGET_SECS,
        )
        .expect("the hook succeeds");
    }
    for index in 0..3 {
        assert!(mock::kv_snapshot().contains_key(&cursor_key("Provider A", index)), "cursor {index} exists");
    }

    // The next pass has two calls: the cursor of batch 2 is gone, the others stay.
    on_playlist_loaded_batch_with_limits(
        &settings,
        "Provider A",
        batch(2, 0, 2),
        &channels,
        1,
        4,
        INVENTORY_BUDGET_SECS,
    )
    .expect("the hook succeeds");
    let keys = mock::kv_snapshot();
    assert!(keys.contains_key(&cursor_key("Provider A", 0)));
    assert!(keys.contains_key(&cursor_key("Provider A", 1)));
    assert!(!keys.contains_key(&cursor_key("Provider A", 2)), "the surplus cursor is removed");
    assert!(
        crate::state::registry::keys_with_prefix(&cursor_key("Provider A", 2)).is_empty(),
        "its registry row is forgotten too"
    );
}

fn feed_settings(label_style: &str, extra: &str) -> Settings {
    let extra = if extra.trim().is_empty() { String::new() } else { format!(",{extra}") };
    settings(&format!(
        r#"{{
            "leagues":["nfl"],
            "timezone":"UTC",
            "days_ahead":3,
            "sources":[{{"input":"Provider A","groups":["^Sports$"]}}],
            "lifecycle":{{
                "create":"before_event",
                "pre_buffer_minutes":60,
                "delete":"after_event",
                "post_buffer_minutes":60,
                "feed_separation":{{"enabled":true,"label_style":"{label_style}"}}
            }}{extra}
        }}"#
    ))
}

fn feed_channel(
    event: Event,
    feed_side: Option<crate::lifecycle::identity::FeedSide>,
    feed_team_id: Option<&str>,
) -> crate::lifecycle::PlannedChannel {
    let suffix = feed_team_id.map_or_else(String::new, |id| format!("-feed-{id}"));
    crate::lifecycle::PlannedChannel {
        id: format!("matchday-event-{}{suffix}", event.id),
        event_id: event.id.clone(),
        segment: None,
        keyword: None,
        feed_side,
        feed_team_id: feed_team_id.map(str::to_string),
        template: None,
        name_inputs: crate::lifecycle::ChannelNameInputs {
            league: event.league.clone(),
            sport: event.sport.clone(),
            ..crate::lifecycle::ChannelNameInputs::default()
        },
        group: "Football | NFL".to_string(),
        number: Some(101),
        members: Vec::new(),
        event,
        create_at_unix: NOW,
        end_at_unix: NOW + 3600,
        delete_at_unix: Some(NOW + 7200),
        live: false,
        live_pinned: None,
    }
}

fn feed_event() -> Event {
    let mut game = event("evt-feed", NOW + 1800);
    game.home.short_name = "Chiefs".to_string();
    game.away.short_name = "Lions".to_string();
    game
}

#[test]
fn feed_separation_labels_channel_names_for_each_style() {
    use crate::lifecycle::identity::FeedSide;

    let game = feed_event();
    let home = feed_channel(game.clone(), Some(FeedSide::Home), Some("12"));
    let away = feed_channel(game.clone(), Some(FeedSide::Away), Some("8"));

    for (style, expected_home, expected_away) in [
        ("team_name", "NFL | DET/KC (Kansas City Chiefs)", "NFL | DET/KC (Detroit Lions)"),
        ("short_name", "NFL | DET/KC (Chiefs)", "NFL | DET/KC (Lions)"),
        ("home_away", "NFL | DET/KC (Home)", "NFL | DET/KC (Away)"),
    ] {
        let cfg = feed_settings(style, "");
        let lifecycle = cfg.lifecycle();
        let renderer = super::Renderer::new(&cfg, &lifecycle, chrono_tz::Tz::UTC, NOW);
        assert_eq!(renderer.channel_name(&home), expected_home, "style={style}");
        assert_eq!(renderer.channel_name(&away), expected_away, "style={style}");
    }

    // ShortName falls back to abbreviation when short_name is empty, then to full name.
    let mut abbrev_fallback = feed_event();
    abbrev_fallback.home.short_name.clear();
    let cfg = feed_settings("short_name", "");
    let lifecycle = cfg.lifecycle();
    let renderer = super::Renderer::new(&cfg, &lifecycle, chrono_tz::Tz::UTC, NOW);
    assert_eq!(
        renderer.channel_name(&feed_channel(abbrev_fallback.clone(), Some(FeedSide::Home), Some("12"))),
        "NFL | DET/KC (KC)"
    );
    abbrev_fallback.away.short_name.clear();
    abbrev_fallback.away.abbreviation.clear();
    assert_eq!(
        renderer.channel_name(&feed_channel(abbrev_fallback, Some(FeedSide::Away), Some("8"))),
        "NFL | /KC (Detroit Lions)"
    );
}

#[test]
fn feed_label_is_skipped_when_template_already_uses_a_feed_variable() {
    use crate::lifecycle::identity::FeedSide;

    let game = feed_event();
    let home = feed_channel(game.clone(), Some(FeedSide::Home), Some("12"));

    for (format, expected) in [
        ("{league} | {matchup_abbrev} - {feed_team}", "NFL | DET @ KC - Kansas City Chiefs"),
        ("{league} | {matchup_abbrev} ({feed_home_away})", "NFL | DET @ KC (Home)"),
        ("{league} | {matchup_abbrev} [{is_home_feed}]", "NFL | DET @ KC [true]"),
        ("{league} | {matchup_abbrev} [{is_away_feed}]", "NFL | DET @ KC [false]"),
        ("{league} | {matchup_abbrev} - {broadcast_feed}", "NFL | DET @ KC - Home Team Feed"),
    ] {
        let extra = format!(
            r#""templates":{{
                "fallback":"FeedCustom",
                "items":[{{
                    "name":"FeedCustom",
                    "template_type":"event",
                    "event_channel_name":"{format}"
                }}]
            }}"#
        );
        let cfg = feed_settings("team_name", &extra);
        let lifecycle = cfg.lifecycle();
        let renderer = super::Renderer::new(&cfg, &lifecycle, chrono_tz::Tz::UTC, NOW);
        assert_eq!(renderer.channel_name(&home), expected, "format={format}");
    }
}

#[test]
fn channel_without_or_unknown_feed_team_gets_no_suffix() {
    use crate::lifecycle::identity::FeedSide;

    let game = feed_event();
    let cfg = feed_settings("team_name", "");
    let lifecycle = cfg.lifecycle();
    let renderer = super::Renderer::new(&cfg, &lifecycle, chrono_tz::Tz::UTC, NOW);

    let no_feed = feed_channel(game.clone(), None, None);
    assert_eq!(renderer.channel_name(&no_feed), "NFL | DET/KC");

    let unknown_feed = feed_channel(game, Some(FeedSide::Home), Some("999"));
    assert_eq!(renderer.channel_name(&unknown_feed), "NFL | DET/KC");
}

#[test]
fn event_name_fallback_gets_feed_label_suffix() {
    use crate::lifecycle::identity::FeedSide;

    let game = feed_event();
    let home = feed_channel(game, Some(FeedSide::Home), Some("12"));
    let cfg = feed_settings(
        "short_name",
        r#""templates":{
            "fallback":"Blank",
            "items":[{
                "name":"Blank",
                "template_type":"event",
                "title_format":"",
                "event_channel_name":""
            }]
        }"#,
    );
    let lifecycle = cfg.lifecycle();
    let renderer = super::Renderer::new(&cfg, &lifecycle, chrono_tz::Tz::UTC, NOW);
    assert_eq!(renderer.channel_name(&home), "Detroit Lions at Kansas City Chiefs (Chiefs)");
}

fn seed_feed_event() {
    let mut game = event("evt-1", NOW + 1800);
    game.home.short_name = "Chiefs".to_string();
    game.away.short_name = "Lions".to_string();
    cache::store("nfl", DAY, &[game], cache::TTL_TODAY_SECS).expect("the day is cached");
}

fn feed_badge_streams() -> Vec<Channel> {
    vec![
        channel(0, "10", &format!("{AWAY} at {HOME} (Away)"), "Sports", ItemType::Live),
        channel(1, "11", &format!("{AWAY} at {HOME} (Home)"), "Sports", ItemType::Live),
    ]
}

#[test]
fn home_and_away_badges_split_one_game_into_two_labelled_channels() {
    use crate::lifecycle::identity::FeedSide;

    for (style, home_name, away_name) in [
        ("team_name", "NFL | DET/KC (Kansas City Chiefs)", "NFL | DET/KC (Detroit Lions)"),
        ("short_name", "NFL | DET/KC (Chiefs)", "NFL | DET/KC (Lions)"),
        ("home_away", "NFL | DET/KC (Home)", "NFL | DET/KC (Away)"),
    ] {
        mock::reset();
        mock::set_now(NOW);
        seed_feed_event();
        let cfg = feed_settings(style, "");
        on_playlist_loaded(&cfg, "Provider A", &feed_badge_streams()).expect("the hook succeeds");

        let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
        let side_of = |key: &str| {
            report.streams.iter().find(|stream| stream.stream_key == key).and_then(|stream| stream.feed_side)
        };
        assert_eq!(side_of("10"), Some(FeedSide::Away), "style={style}");
        assert_eq!(side_of("11"), Some(FeedSide::Home), "style={style}");

        let result = reconcile(&cfg, &request("Main TV")).expect("the reconcile succeeds");
        assert_eq!(result.channels.len(), 2, "style={style}: both feeds get a channel");
        let mut names: std::collections::BTreeMap<String, String> =
            result.channels.iter().map(|channel| (channel.id.clone(), channel.value.name.clone())).collect();
        assert_eq!(
            names.remove(&format!("{EVENT_TVG_PREFIX}evt-1-feed-12")).as_deref(),
            Some(home_name),
            "style={style}"
        );
        assert_eq!(
            names.remove(&format!("{EVENT_TVG_PREFIX}evt-1-feed-8")).as_deref(),
            Some(away_name),
            "style={style}"
        );
        assert!(names.is_empty(), "style={style}: unexpected channels {names:?}");
    }
}

#[test]
fn home_and_away_badges_keep_one_channel_when_separation_is_off() {
    mock::reset();
    mock::set_now(NOW);
    seed_feed_event();
    let cfg = settings(
        r#"{
            "leagues":["nfl"],
            "timezone":"UTC",
            "days_ahead":3,
            "sources":[{"input":"Provider A","groups":["^Sports$"]}],
            "lifecycle":{
                "create":"before_event",
                "pre_buffer_minutes":60,
                "delete":"after_event",
                "post_buffer_minutes":60,
                "feed_separation":{"enabled":false,"label_style":"home_away"}
            }
        }"#,
    );
    on_playlist_loaded(&cfg, "Provider A", &feed_badge_streams()).expect("the hook succeeds");

    let result = reconcile(&cfg, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "disabled separation keeps the single channel");
    assert_eq!(result.channels[0].id, format!("{EVENT_TVG_PREFIX}evt-1"));
    assert_eq!(result.channels[0].value.name, "NFL | DET/KC");
}

#[test]
fn a_terms_change_reclassifies_streams_on_the_next_pass() {
    use crate::lifecycle::identity::FeedSide;

    mock::reset();
    mock::set_now(NOW);
    seed_feed_event();
    let streams = vec![
        channel(0, "10", &format!("{AWAY} at {HOME} (AwayOf)"), "Sports", ItemType::Live),
        channel(1, "11", &format!("{AWAY} at {HOME} (HomeOf)"), "Sports", ItemType::Live),
    ];
    let without_terms = feed_settings("home_away", "");
    on_playlist_loaded(&without_terms, "Provider A", &streams).expect("the first hook succeeds");
    let first = matches::load("Provider A").expect("the first report reads").expect("the first report exists");
    assert_eq!(first.streams.len(), 2);
    assert!(first.streams.iter().all(|stream| stream.feed_side.is_none()), "unknown badges carry no side yet");

    let with_terms = settings(
        r#"{
            "leagues":["nfl"],
            "timezone":"UTC",
            "days_ahead":3,
            "sources":[{"input":"Provider A","groups":["^Sports$"]}],
            "lifecycle":{
                "create":"before_event",
                "pre_buffer_minutes":60,
                "delete":"after_event",
                "post_buffer_minutes":60,
                "feed_separation":{
                    "enabled":true,
                    "label_style":"home_away",
                    "home_terms":["HomeOf"],
                    "away_terms":["AwayOf"]
                }
            }
        }"#,
    );
    assert_ne!(
        super::settings_fingerprint(&without_terms),
        super::settings_fingerprint(&with_terms),
        "a terms change must invalidate the remembered verdicts"
    );

    on_playlist_loaded(&with_terms, "Provider A", &streams).expect("the second hook succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    let side_of =
        |key: &str| report.streams.iter().find(|stream| stream.stream_key == key).and_then(|stream| stream.feed_side);
    assert_eq!(side_of("10"), Some(FeedSide::Away), "reclassified with the new terms");
    assert_eq!(side_of("11"), Some(FeedSide::Home), "reclassified with the new terms");

    let result = reconcile(&with_terms, &request("Main TV")).expect("the second reconcile succeeds");
    assert_eq!(result.channels.len(), 2, "the configured terms split the game");
}

#[test]
fn a_linear_channel_joins_the_event_its_guide_shows() {
    mock::reset();
    mock::set_now(NOW);
    let start = NOW + 1800;
    seed_event(start);
    let with_linear = settings(
        r#"{
            "leagues":["nfl"],
            "timezone":"UTC",
            "days_ahead":3,
            "fallback_streams":"failover",
            "sources":[{"input":"Provider A","groups":["^Sports$"],"linear":["^ESPN"]}],
            "lifecycle":{"create":"before_event","pre_buffer_minutes":60,"delete":"after_event","post_buffer_minutes":60}
        }"#,
    );
    let mut channels = two_streams();
    let with_guide = |handle: u32, id: &str, name: &str, epg_id: Option<&str>| Channel {
        epg_id: epg_id.map(str::to_string),
        ..channel(handle, id, name, "USA", ItemType::Live)
    };
    channels.push(with_guide(2, "20", "ESPN 2", Some("espn2.us")));
    channels.push(with_guide(5, "05", "ESPN News", Some("espnews.us")));
    channels.push(with_guide(3, "21", "ESPN 3", None));
    channels.push(with_guide(4, "22", "CNN", Some("cnn.us")));
    on_playlist_loaded(&with_linear, "Provider A", &channels).expect("the hook succeeds");

    let keys: Vec<String> = inventory::load("Provider A")
        .expect("the inventory reads")
        .expect("the inventory exists")
        .into_iter()
        .map(|stream| stream.stream_key)
        .collect();
    assert_eq!(keys, ["05", "10", "11", "20"], "a linear channel needs a guide id and a listed name");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert_eq!(report.streams.len(), 2, "the name of a linear channel is not matched");

    // No guide yet: the event channel is built from the event streams alone.
    let before = reconcile(&with_linear, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(before.channels.len(), 2, "one channel per stream");
    assert!(!format!("{:?}", before.channels).contains("/20.ts"));

    mock::add_guide_programme("Main TV", "espn2.us", start, start + 10_800, &format!("{AWAY} at {HOME}"));
    let after = reconcile(&with_linear, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(after.channels.len(), 3, "the linear channel is one more stream of the event");
    assert!(after.channels.iter().all(|channel| channel.failover_group == after.channels[0].failover_group));
    assert!(format!("{:?}", after.channels).contains("https://provider.example/20.ts"));

    // The user keeps the channel out, also while the game runs.
    mock::set_now(start + 600);
    let live = reconcile(&with_linear, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(live.channels.len(), 3);
    crate::state::user::set_correction("Provider A", "20", Some("ignore")).expect("the correction is stored");
    let ignored = reconcile(&with_linear, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(ignored.channels.len(), 2);
    assert!(!format!("{:?}", ignored.channels).contains("/20.ts"));

    // A pinned event counts without the guide.
    crate::state::user::set_correction("Provider A", "20", Some("evt-1")).expect("the correction is stored");
    let pinned = reconcile(&with_linear, &request("Other TV")).expect("the reconcile succeeds");
    assert!(format!("{:?}", pinned.channels).contains("/20.ts"));

    // A pinned channel stays behind the streams that name the game, whatever its key is.
    crate::state::user::set_correction("Provider A", "05", Some("evt-1")).expect("the correction is stored");
    let ordered = reconcile(&with_linear, &request("Third TV")).expect("the reconcile succeeds");
    let first = format!("{:?}", ordered.channels.first());
    assert!(first.contains("/10.ts") || first.contains("/11.ts"), "{first}");
}

#[test]
fn a_test_match_has_one_programme_per_day_and_filler_between_the_days() {
    const DAY: i64 = 86_400;
    let settings = settings(
        r#"{"leagues":["cricket-test"],"templates":{"items":[{"name":"T","template_type":"event",
            "title_format":"{match_day}: {home_team}","pregame_enabled":true,"postgame_enabled":true,
            "xmltv_flags":{"live":true},"pregame_fallback":{"title":"Next {match_day}"},
            "postgame_fallback":{"title":"Finished"}}],
            "fallback":"T"}}"#,
    );
    let mut test = event("evt-test", NOW);
    test.league = "cricket-test".to_string();
    test.sport = "cricket".to_string();
    test.status.state = StatusState::Live;
    test.sessions = (0..3)
        .map(|day| RacingSession {
            code: format!("day{}", day + 1),
            name: format!("Day {}", day + 1),
            start_unix: NOW + day * DAY,
            ..RacingSession::default()
        })
        .collect();
    let home = test.home.name.clone();
    // Eight hours a day, not the usual seven, as a custom duration sets it.
    let end = NOW + 2 * DAY + 8 * 3600;
    let channel = crate::lifecycle::PlannedChannel {
        create_at_unix: NOW - 3600,
        end_at_unix: end,
        delete_at_unix: Some(end + 3600),
        ..feed_channel(test, None, None)
    };

    let lifecycle = settings.lifecycle();
    // Between day 1 and day 2.
    let renderer = super::Renderer::new(&settings, &lifecycle, chrono_tz::Tz::UTC, NOW + 20 * 3600);
    let mut programmes = renderer.programmes(&channel, "ch");
    programmes.sort_by_key(|programme| programme.start);

    assert_eq!(programmes.first().map(|programme| programme.start), Some(NOW - 3600));
    assert_eq!(programmes.last().map(|programme| programme.stop), Some(end + 3600));
    assert!(programmes.windows(2).all(|pair| pair[0].stop == pair[1].start), "no gap and no overlap");
    assert!(programmes.iter().all(|programme| !programme.is_live), "no day is on");
    let lengths: Vec<i64> = programmes
        .iter()
        .filter(|programme| programme.title.as_deref().is_some_and(|title| title.starts_with("Day ")))
        .map(|programme| programme.stop - programme.start)
        .collect();
    assert_eq!(lengths, [8 * 3600; 3], "every day has the length of the last");
    let mut titles: Vec<String> = programmes.into_iter().filter_map(|programme| programme.title).collect();
    titles.dedup();
    assert_eq!(
        titles,
        [
            "Next Day 1".to_string(),
            format!("Day 1: {home}"),
            "Next Day 2".to_string(),
            format!("Day 2: {home}"),
            "Next Day 3".to_string(),
            format!("Day 3: {home}"),
            "Finished".to_string(),
        ]
    );

    let renderer = super::Renderer::new(&settings, &lifecycle, chrono_tz::Tz::UTC, NOW + DAY + 3600);
    let live: Vec<i64> = renderer
        .programmes(&channel, "ch")
        .into_iter()
        .filter(|programme| programme.is_live)
        .map(|programme| programme.start)
        .collect();
    assert_eq!(live, [NOW + DAY], "only the day that is on is live");
}

#[test]
fn a_sub_second_custom_duration_falls_back_to_the_test_day_length() {
    const DAY: i64 = 86_400;
    let settings = settings(
        r#"{"leagues":["cricket-test"],"templates":{"items":[{"name":"T","template_type":"event",
            "title_format":"{match_day}: {home_team}","game_duration_mode":"custom","game_duration_override":0.0001,
            "pregame_enabled":true,"postgame_enabled":true,
            "xmltv_flags":{"live":true},"pregame_fallback":{"title":"Next {match_day}"},
            "postgame_fallback":{"title":"Finished"}}],
            "fallback":"T"}}"#,
    );
    let mut test = event("evt-test-sub", NOW);
    test.league = "cricket-test".to_string();
    test.sport = "cricket".to_string();
    test.status.state = StatusState::Live;
    test.sessions = (0..3)
        .map(|day| RacingSession {
            code: format!("day{}", day + 1),
            name: format!("Day {}", day + 1),
            start_unix: NOW + day * DAY,
            ..RacingSession::default()
        })
        .collect();
    let lifecycle = settings.lifecycle();
    let resolved = crate::lifecycle::assignment::resolve_event_template(
        &lifecycle.template_assignments,
        &lifecycle.templates,
        lifecycle.template_fallback.as_deref(),
        "cricket",
        "cricket-test",
    )
    .expect("the fallback template resolves");
    assert_eq!(resolved.duration_override, None);
    let window = crate::lifecycle::timing::lifecycle_window(&test, resolved.duration_override, None, &lifecycle.timing);
    assert_eq!(window.end_at_unix, NOW + 2 * DAY + 7 * 3600);
    let channel = crate::lifecycle::PlannedChannel {
        create_at_unix: window.create_at_unix,
        end_at_unix: window.end_at_unix,
        delete_at_unix: window.delete_at_unix,
        template: Some(resolved),
        ..feed_channel(test, None, None)
    };
    let renderer = super::Renderer::new(&settings, &lifecycle, chrono_tz::Tz::UTC, NOW + DAY + 3600);
    let programmes = renderer.programmes(&channel, "ch");
    let lengths: Vec<i64> = programmes
        .iter()
        .filter(|programme| programme.title.as_deref().is_some_and(|title| title.starts_with("Day ")))
        .map(|programme| programme.stop - programme.start)
        .collect();
    assert_eq!(lengths, [7 * 3600; 3], "every day renders with the fallback day length");
}

#[test]
fn team_name_feed_marks_split_the_nba_example_streams() {
    use crate::lifecycle::identity::FeedSide;

    const DEC27: i64 = 1_798_372_800;
    mock::reset();
    mock::set_now(DEC27);
    let mut home = team("30", "Oklahoma City Thunder", "OKC");
    home.short_name = "Thunder".to_string();
    home.league = "nba".to_string();
    home.sport = "basketball".to_string();
    home.location = Some("Oklahoma City".to_string());
    let mut away = team("14", "Houston Rockets", "HOU");
    away.short_name = "Rockets".to_string();
    away.league = "nba".to_string();
    away.sport = "basketball".to_string();
    away.location = Some("Houston".to_string());
    let mut game = event("evt-nba", DEC27 + 1800);
    game.league = "nba".to_string();
    game.sport = "basketball".to_string();
    game.name = "Houston Rockets at Oklahoma City Thunder".to_string();
    game.short_name = "HOU @ OKC".to_string();
    game.home = home;
    game.away = away;
    cache::store("nba", 20261227, &[game], cache::TTL_TODAY_SECS).expect("the day is cached");

    let nba_settings = |source_extra: &str| {
        settings(&format!(
            r#"{{
                "leagues":["nba"],
                "timezone":"UTC",
                "days_ahead":3,
                "sources":[{{"input":"Provider A","groups":["^Sports$"]{source_extra}}}],
                "lifecycle":{{
                    "create":"before_event",
                    "pre_buffer_minutes":60,
                    "delete":"after_event",
                    "post_buffer_minutes":60,
                    "feed_separation":{{"enabled":true,"label_style":"team_name"}}
                }}
            }}"#
        ))
    };
    let streams = vec![
        channel(
            0,
            "10",
            "NBA League Pass 01: Rockets vs Thunder (Rockets In-Arena) @ 27 Dec 03:30 PM ET",
            "Sports",
            ItemType::Live,
        ),
        channel(
            1,
            "11",
            "NBA League Pass 02: Rockets vs Thunder (Thunder In-Arena) @ 27 Dec 03:30 PM ET",
            "Sports",
            ItemType::Live,
        ),
    ];
    let cfg = nba_settings("");
    on_playlist_loaded(&cfg, "Provider A", &streams).expect("the first hook succeeds");
    // A second pass replays the cached verdicts and keeps the sides.
    on_playlist_loaded(&cfg, "Provider A", &streams).expect("the cache-hit hook succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    let side_of =
        |key: &str| report.streams.iter().find(|stream| stream.stream_key == key).and_then(|stream| stream.feed_side);
    assert_eq!(side_of("10"), Some(FeedSide::Away));
    assert_eq!(side_of("11"), Some(FeedSide::Home));

    let result = reconcile(&cfg, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 2, "the team-name feeds get separate channels");
    let mut names: std::collections::BTreeMap<String, String> =
        result.channels.iter().map(|channel| (channel.id.clone(), channel.value.name.clone())).collect();
    assert_eq!(
        names.remove(&format!("{EVENT_TVG_PREFIX}evt-nba-feed-14")).as_deref(),
        Some("NBA | HOU/OKC (Houston Rockets)")
    );
    assert_eq!(
        names.remove(&format!("{EVENT_TVG_PREFIX}evt-nba-feed-30")).as_deref(),
        Some("NBA | HOU/OKC (Oklahoma City Thunder)")
    );
    assert!(names.is_empty(), "unexpected channels {names:?}");

    // A feed_team change invalidates the cached verdicts and reclassifies.
    let with_feed_team = nba_settings(r#","feed_team":"\\((?P<feed_team>[A-Za-z]+) In-Arena\\)""#);
    assert_ne!(super::settings_fingerprint(&cfg), super::settings_fingerprint(&with_feed_team));
    assert_ne!(super::feed_terms_fingerprint(&cfg), super::feed_terms_fingerprint(&with_feed_team));
    on_playlist_loaded(&with_feed_team, "Provider A", &streams).expect("the reclassified hook succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    let side_of =
        |key: &str| report.streams.iter().find(|stream| stream.stream_key == key).and_then(|stream| stream.feed_side);
    assert_eq!(side_of("10"), Some(FeedSide::Away), "reclassified with feed_team");
    assert_eq!(side_of("11"), Some(FeedSide::Home), "reclassified with feed_team");
    let result = reconcile(&with_feed_team, &request("Main TV")).expect("the second reconcile succeeds");
    assert_eq!(result.channels.len(), 2);
}

#[test]
fn a_live_correction_re_resolves_the_feed_side_against_the_corrected_event() {
    use crate::lifecycle::identity::FeedSide;

    const DEC27: i64 = 1_798_372_800;
    mock::reset();
    mock::set_now(DEC27);
    let rockets = |id: &str| {
        let mut team = team(id, "Houston Rockets", "HOU");
        team.short_name = "Rockets".to_string();
        team.league = "nba".to_string();
        team.sport = "basketball".to_string();
        team.location = Some("Houston".to_string());
        team
    };
    let thunder = |id: &str| {
        let mut team = team(id, "Oklahoma City Thunder", "OKC");
        team.short_name = "Thunder".to_string();
        team.league = "nba".to_string();
        team.sport = "basketball".to_string();
        team.location = Some("Oklahoma City".to_string());
        team
    };
    let mut evt_a = event("evt-a", DEC27 + 30_600);
    evt_a.league = "nba".to_string();
    evt_a.sport = "basketball".to_string();
    evt_a.name = "Oklahoma City Thunder at Houston Rockets".to_string();
    evt_a.short_name = "OKC @ HOU".to_string();
    evt_a.home = rockets("14");
    evt_a.away = thunder("30");
    let mut evt_b = event("evt-b", DEC27 + 1800);
    evt_b.league = "nba".to_string();
    evt_b.sport = "basketball".to_string();
    evt_b.name = "Houston Rockets at Oklahoma City Thunder".to_string();
    evt_b.short_name = "HOU @ OKC".to_string();
    evt_b.home = thunder("30");
    evt_b.away = rockets("14");
    cache::store("nba", 20261227, &[evt_a, evt_b], cache::TTL_TODAY_SECS).expect("the day is cached");

    let cfg = settings(
        r#"{
            "leagues":["nba"],
            "timezone":"UTC",
            "days_ahead":3,
            "sources":[{"input":"Provider A","groups":["^Sports$"]}],
            "lifecycle":{
                "create":"before_event",
                "pre_buffer_minutes":60,
                "delete":"after_event",
                "post_buffer_minutes":60,
                "feed_separation":{"enabled":true,"label_style":"team_name"}
            }
        }"#,
    );
    let streams = vec![channel(
        0,
        "10",
        "NBA League Pass 01: Rockets vs Thunder (Rockets In-Arena) @ 27 Dec 03:30 PM ET",
        "Sports",
        ItemType::Live,
    )];
    on_playlist_loaded(&cfg, "Provider A", &streams).expect("the hook succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    let record = report.streams.iter().find(|stream| stream.stream_key == "10").expect("the stream record");
    assert_eq!(record.event_id.as_deref(), Some("evt-a"), "{report:?}");
    assert_eq!(record.feed_side, Some(FeedSide::Home), "{report:?}");

    crate::state::user::set_correction("Provider A", "10", Some("evt-b")).expect("the correction is stored");
    let result = reconcile(&cfg, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "{result:?}");
    assert_eq!(result.channels[0].id, format!("{EVENT_TVG_PREFIX}evt-b-feed-14"));
    assert_eq!(result.channels[0].value.name, "NBA | HOU/OKC (Houston Rockets)");

    let state = crate::state::plans::load("target", "Main TV").expect("the plan reads").expect("the plan exists");
    let stored = state.channels.iter().find(|channel| channel.event_id == "evt-b").expect("the corrected channel");
    assert_eq!(stored.feed_side, Some(FeedSide::Away));
    assert_eq!(stored.feed_team_id.as_deref(), Some("14"));
}

#[test]
fn a_live_correction_with_malformed_aliases_still_resolves_the_feed_side() {
    use crate::lifecycle::identity::FeedSide;

    const DEC27: i64 = 1_798_372_800;
    mock::reset();
    mock::set_now(DEC27);
    let rockets = |id: &str| {
        let mut team = team(id, "Houston Rockets", "HOU");
        team.short_name = "Rockets".to_string();
        team.league = "nba".to_string();
        team.sport = "basketball".to_string();
        team.location = Some("Houston".to_string());
        team
    };
    let thunder = |id: &str| {
        let mut team = team(id, "Oklahoma City Thunder", "OKC");
        team.short_name = "Thunder".to_string();
        team.league = "nba".to_string();
        team.sport = "basketball".to_string();
        team.location = Some("Oklahoma City".to_string());
        team
    };
    let mut evt_a = event("evt-a", DEC27 + 30_600);
    evt_a.league = "nba".to_string();
    evt_a.sport = "basketball".to_string();
    evt_a.name = "Oklahoma City Thunder at Houston Rockets".to_string();
    evt_a.short_name = "OKC @ HOU".to_string();
    evt_a.home = rockets("14");
    evt_a.away = thunder("30");
    let mut evt_b = event("evt-b", DEC27 + 1800);
    evt_b.league = "nba".to_string();
    evt_b.sport = "basketball".to_string();
    evt_b.name = "Houston Rockets at Oklahoma City Thunder".to_string();
    evt_b.short_name = "HOU @ OKC".to_string();
    evt_b.home = thunder("30");
    evt_b.away = rockets("14");
    cache::store("nba", 20261227, &[evt_a, evt_b], cache::TTL_TODAY_SECS).expect("the day is cached");

    let cfg = settings(
        r#"{
            "leagues":["nba"],
            "timezone":"UTC",
            "days_ahead":3,
            "sources":[{"input":"Provider A","groups":["^Sports$"]}],
            "lifecycle":{
                "create":"before_event",
                "pre_buffer_minutes":60,
                "delete":"after_event",
                "post_buffer_minutes":60,
                "feed_separation":{"enabled":true,"label_style":"team_name"}
            }
        }"#,
    );
    let streams = vec![channel(
        0,
        "10",
        "NBA League Pass 01: Rockets vs Thunder (Rockets In-Arena) @ 27 Dec 03:30 PM ET",
        "Sports",
        ItemType::Live,
    )];
    on_playlist_loaded(&cfg, "Provider A", &streams).expect("the hook succeeds");
    crate::state::chunk::store("aliases", &"malformed").expect("the malformed aliases store");
    crate::state::user::set_correction("Provider A", "10", Some("evt-b")).expect("the correction is stored");
    let result = reconcile(&cfg, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "{result:?}");
    assert_eq!(result.channels[0].id, format!("{EVENT_TVG_PREFIX}evt-b-feed-14"));
    let state = crate::state::plans::load("target", "Main TV").expect("the plan reads").expect("the plan exists");
    let stored = state.channels.iter().find(|channel| channel.event_id == "evt-b").expect("the corrected channel");
    assert_eq!(stored.feed_side, Some(FeedSide::Away));
    assert_eq!(stored.feed_team_id.as_deref(), Some("14"));
}

#[test]
fn live_correction_tennis_feed_side_parity_between_loaded_and_reconcile() {
    mock::reset();
    mock::set_now(NOW);
    let alcaraz = |id: &str| {
        let mut player = team(id, "Carlos Alcaraz", "ALC");
        player.short_name = "Alcaraz".to_string();
        player.league = "atp".to_string();
        player.sport = "tennis".to_string();
        player
    };
    let sinner = |id: &str| {
        let mut player = team(id, "Jannik Sinner", "SIN");
        player.short_name = "Sinner".to_string();
        player.league = "atp".to_string();
        player.sport = "tennis".to_string();
        player
    };
    let mut evt_a = event("evt-a", NOW + 1800);
    evt_a.league = "atp".to_string();
    evt_a.sport = "tennis".to_string();
    evt_a.name = "Carlos Alcaraz vs Jannik Sinner".to_string();
    evt_a.short_name = "Alcaraz vs Sinner".to_string();
    evt_a.home = alcaraz("1");
    evt_a.away = sinner("2");
    let mut evt_b = event("evt-b", NOW + 2700);
    evt_b.league = "atp".to_string();
    evt_b.sport = "tennis".to_string();
    evt_b.name = "Jannik Sinner vs Carlos Alcaraz".to_string();
    evt_b.short_name = "Sinner vs Alcaraz".to_string();
    evt_b.home = sinner("2");
    evt_b.away = alcaraz("1");
    cache::store("atp", DAY, &[evt_a, evt_b], cache::TTL_TODAY_SECS).expect("the day is cached");

    let cfg = settings(
        r#"{
            "leagues":["nba","atp"],
            "timezone":"UTC",
            "days_ahead":3,
            "sources":[{"input":"Provider A","groups":["^Sports$"],"leagues":["atp"]}],
            "lifecycle":{
                "create":"before_event",
                "pre_buffer_minutes":60,
                "delete":"after_event",
                "post_buffer_minutes":60,
                "feed_separation":{"enabled":true,"label_style":"team_name"}
            }
        }"#,
    );
    let streams = vec![channel(0, "10", "Carlos Alcaraz vs Jannik Sinner (Alcaraz Feed)", "Sports", ItemType::Live)];
    on_playlist_loaded(&cfg, "Provider A", &streams).expect("the hook succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    let record = report.streams.iter().find(|stream| stream.stream_key == "10").expect("the stream record exists");
    assert_eq!(record.feed_side, None, "{report:?}");

    crate::state::user::set_correction("Provider A", "10", Some("evt-b")).expect("the correction is stored");
    let result = reconcile(&cfg, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "{result:?}");
    assert_eq!(result.channels[0].id, format!("{EVENT_TVG_PREFIX}evt-b"));
    assert!(!result.channels[0].id.contains("-feed-"), "{result:?}");
    let state = crate::state::plans::load("target", "Main TV").expect("the plan reads").expect("the plan exists");
    let stored = state.channels.iter().find(|channel| channel.event_id == "evt-b").expect("the corrected channel");
    assert_eq!(stored.feed_side, None);
    assert_eq!(stored.feed_team_id, None);
    assert!(!stored.id.contains("-feed-"), "{stored:?}");
    let first_ids: Vec<String> = result.channels.iter().map(|channel| channel.id.clone()).collect();
    let first_stored = (stored.id.clone(), stored.feed_side, stored.feed_team_id.clone());

    on_playlist_loaded(&cfg, "Provider A", &streams).expect("the second hook succeeds");
    let report = matches::load("Provider A").expect("the second report reads").expect("the second report exists");
    let record = report.streams.iter().find(|stream| stream.stream_key == "10").expect("the stream record exists");
    assert_eq!(record.feed_side, None, "{report:?}");
    let result = reconcile(&cfg, &request("Main TV")).expect("the second reconcile succeeds");
    let second_ids: Vec<String> = result.channels.iter().map(|channel| channel.id.clone()).collect();
    assert_eq!(second_ids, first_ids);
    let state = crate::state::plans::load("target", "Main TV").expect("the plan reads").expect("the plan exists");
    let stored = state.channels.iter().find(|channel| channel.event_id == "evt-b").expect("the corrected channel");
    assert_eq!((stored.id.clone(), stored.feed_side, stored.feed_team_id.clone()), first_stored);
    assert_eq!(stored.feed_side, None);
    assert_eq!(stored.feed_team_id, None);
}

#[test]
fn live_correction_ufc_feed_side_parity_between_loaded_and_reconcile() {
    mock::reset();
    mock::set_now(NOW);
    let fighter_one = |id: &str| {
        let mut fighter = team(id, "Fighter One", "F1");
        fighter.short_name = "One".to_string();
        fighter.league = "ufc".to_string();
        fighter.sport = "mma".to_string();
        fighter
    };
    let fighter_two = |id: &str| {
        let mut fighter = team(id, "Fighter Two", "F2");
        fighter.short_name = "Two".to_string();
        fighter.league = "ufc".to_string();
        fighter.sport = "mma".to_string();
        fighter
    };
    let mut evt_a = event("evt-a", NOW + 2700);
    evt_a.league = "ufc".to_string();
    evt_a.sport = "mma".to_string();
    evt_a.name = "UFC Fight Night: Fighter One vs Fighter Two".to_string();
    evt_a.short_name = "Fighter One vs Fighter Two".to_string();
    evt_a.home = fighter_one("1");
    evt_a.away = fighter_two("2");
    let mut evt_b = event("evt-b", NOW + 1800);
    evt_b.league = "ufc".to_string();
    evt_b.sport = "mma".to_string();
    evt_b.name = "UFC Fight Night: Fighter Two vs Fighter One".to_string();
    evt_b.short_name = "Fighter Two vs Fighter One".to_string();
    evt_b.home = fighter_two("2");
    evt_b.away = fighter_one("1");
    cache::store("ufc", DAY, &[evt_a, evt_b], cache::TTL_TODAY_SECS).expect("the day is cached");

    let cfg = settings(
        r#"{
            "leagues":["ufc"],
            "timezone":"UTC",
            "days_ahead":3,
            "sources":[{"input":"Provider A","groups":["^Sports$"]}],
            "lifecycle":{
                "create":"before_event",
                "pre_buffer_minutes":60,
                "delete":"after_event",
                "post_buffer_minutes":60,
                "feed_separation":{"enabled":true,"label_style":"team_name"}
            }
        }"#,
    );
    let streams = vec![channel(0, "10", "Fighter One vs Fighter Two (Fighter One Feed)", "Sports", ItemType::Live)];
    on_playlist_loaded(&cfg, "Provider A", &streams).expect("the hook succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    let record = report.streams.iter().find(|stream| stream.stream_key == "10").expect("the stream record exists");
    assert_eq!(record.feed_side, None, "{report:?}");

    crate::state::user::set_correction("Provider A", "10", Some("evt-b")).expect("the correction is stored");
    let result = reconcile(&cfg, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "{result:?}");
    assert_eq!(result.channels[0].id, format!("{EVENT_TVG_PREFIX}evt-b"));
    assert!(!result.channels[0].id.contains("-feed-"), "{result:?}");
    let state = crate::state::plans::load("target", "Main TV").expect("the plan reads").expect("the plan exists");
    let stored = state.channels.iter().find(|channel| channel.event_id == "evt-b").expect("the corrected channel");
    assert_eq!(stored.feed_side, None);
    assert_eq!(stored.feed_team_id, None);
    assert!(!stored.id.contains("-feed-"), "{stored:?}");
    let first_ids: Vec<String> = result.channels.iter().map(|channel| channel.id.clone()).collect();
    let first_stored = (stored.id.clone(), stored.feed_side, stored.feed_team_id.clone());

    on_playlist_loaded(&cfg, "Provider A", &streams).expect("the second hook succeeds");
    let report = matches::load("Provider A").expect("the second report reads").expect("the second report exists");
    let record = report.streams.iter().find(|stream| stream.stream_key == "10").expect("the stream record exists");
    assert_eq!(record.feed_side, None, "{report:?}");
    let result = reconcile(&cfg, &request("Main TV")).expect("the second reconcile succeeds");
    let second_ids: Vec<String> = result.channels.iter().map(|channel| channel.id.clone()).collect();
    assert_eq!(second_ids, first_ids);
    let state = crate::state::plans::load("target", "Main TV").expect("the plan reads").expect("the plan exists");
    let stored = state.channels.iter().find(|channel| channel.event_id == "evt-b").expect("the corrected channel");
    assert_eq!((stored.id.clone(), stored.feed_side, stored.feed_team_id.clone()), first_stored);
    assert_eq!(stored.feed_side, None);
    assert_eq!(stored.feed_team_id, None);
}

#[test]
fn a_pinned_correction_outside_source_leagues_keeps_its_feed_side_across_loaded() {
    use crate::lifecycle::identity::FeedSide;

    const DEC27: i64 = 1_798_372_800;
    mock::reset();
    mock::set_now(DEC27);
    let cfg = settings(
        r#"{
            "leagues":["nfl","nba"],
            "timezone":"UTC",
            "days_ahead":3,
            "sources":[{"input":"Provider A","groups":["^Sports$"],"leagues":["nfl"]}],
            "lifecycle":{
                "create":"before_event",
                "pre_buffer_minutes":60,
                "delete":"after_event",
                "post_buffer_minutes":60,
                "feed_separation":{"enabled":true,"label_style":"team_name"}
            }
        }"#,
    );
    let mut home = team("30", "Oklahoma City Thunder", "OKC");
    home.short_name = "Thunder".to_string();
    home.league = "nba".to_string();
    home.sport = "basketball".to_string();
    home.location = Some("Oklahoma City".to_string());
    let mut away = team("14", "Houston Rockets", "HOU");
    away.short_name = "Rockets".to_string();
    away.league = "nba".to_string();
    away.sport = "basketball".to_string();
    away.location = Some("Houston".to_string());
    let mut game = event("evt-nba", DEC27 + 1800);
    game.league = "nba".to_string();
    game.sport = "basketball".to_string();
    game.name = "Houston Rockets at Oklahoma City Thunder".to_string();
    game.short_name = "HOU @ OKC".to_string();
    game.home = home;
    game.away = away;
    cache::store("nba", 20261227, &[game], cache::TTL_TODAY_SECS).expect("the day is cached");
    cache::store("nfl", 20261227, &[], cache::TTL_TODAY_SECS).expect("the day is cached");
    let streams = vec![
        channel(
            0,
            "10",
            "NBA League Pass 01: Rockets vs Thunder (Rockets In-Arena) @ 27 Dec 03:30 PM ET",
            "Sports",
            ItemType::Live,
        ),
        channel(
            1,
            "11",
            "NBA League Pass 02: Rockets vs Thunder (Thunder In-Arena) @ 27 Dec 03:30 PM ET",
            "Sports",
            ItemType::Live,
        ),
    ];

    on_playlist_loaded(&cfg, "Provider A", &streams).expect("the hook succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    for key in ["10", "11"] {
        let record = report.streams.iter().find(|stream| stream.stream_key == key).expect("the stream record exists");
        assert_ne!(record.event_id.as_deref(), Some("evt-nba"), "stream {key} must not match evt-nba");
    }

    crate::state::user::set_correction("Provider A", "10", Some("evt-nba")).expect("the correction is stored");
    let result = reconcile(&cfg, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "{result:?}");
    assert_eq!(result.channels[0].id, format!("{EVENT_TVG_PREFIX}evt-nba-feed-14"));
    assert_eq!(result.channels[0].value.name, "NBA | HOU/OKC (Houston Rockets)");
    let state = crate::state::plans::load("target", "Main TV").expect("the plan reads").expect("the plan exists");
    let stored = state.channels.iter().find(|channel| channel.event_id == "evt-nba").expect("the corrected channel");
    assert_eq!(stored.feed_side, Some(FeedSide::Away));
    assert_eq!(stored.feed_team_id.as_deref(), Some("14"));

    on_playlist_loaded(&cfg, "Provider A", &streams).expect("the second hook succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    let record = report.streams.iter().find(|stream| stream.stream_key == "10").expect("the stream record exists");
    assert_eq!(record.category, MatchCategory::Matched);
    assert_eq!(record.event_id.as_deref(), Some("evt-nba"));
    assert_eq!(record.league.as_deref(), Some("nba"));
    assert_eq!(record.match_method.as_deref(), Some("user_corrected"));
    assert_eq!(record.feed_side, Some(FeedSide::Away));
    let other = report.streams.iter().find(|stream| stream.stream_key == "11").expect("the stream record exists");
    assert_ne!(other.category, MatchCategory::Matched);
    assert_eq!(other.event_id, None);

    let result = reconcile(&cfg, &request("Main TV")).expect("the second reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "{result:?}");
    assert_eq!(result.channels[0].id, format!("{EVENT_TVG_PREFIX}evt-nba-feed-14"));
    let state = crate::state::plans::load("target", "Main TV").expect("the plan reads").expect("the plan exists");
    let stored = state.channels.iter().find(|channel| channel.event_id == "evt-nba").expect("the corrected channel");
    assert_eq!(stored.feed_side, Some(FeedSide::Away));
    assert_eq!(stored.feed_team_id.as_deref(), Some("14"));
}

// --- art_base_url: starter fallback, configured base, absolute passthrough --

/// Seeds one event whose teams carry `home_logo` / `away_logo`, plus two streams.
fn seed_event_with_logos(start_unix: i64, home_logo: Option<&str>, away_logo: Option<&str>) {
    let mut seeded = event("evt-1", start_unix);
    seeded.home.logo_url = home_logo.map(str::to_string);
    seeded.away.logo_url = away_logo.map(str::to_string);
    cache::store("nfl", DAY, &[seeded], cache::TTL_TODAY_SECS).expect("the day is cached");
}

#[test]
fn empty_art_base_url_omits_starter_art_and_event_logo_falls_back_to_provider_logos() {
    mock::reset();
    mock::set_now(NOW);
    // Home logo is relative and must be skipped with an empty base URL; the
    // league NFL logo is the next absolute fallback.
    seed_event_with_logos(NOW + 1800, Some("logos/home.png"), Some("https://cdn.example/away.png"));
    let settings = base_settings("");
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");

    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1);
    // The relative home logo is skipped; the absolute away logo is next.
    assert_eq!(result.channels[0].value.logo, "https://cdn.example/away.png");
    assert!(!result.channels[0].value.logo.is_empty());
    assert!(
        !result.channels[0].value.logo.starts_with("nfl/") && !result.channels[0].value.logo.contains("logo.png?style"),
        "relative starter path leaked into the channel logo: {}",
        result.channels[0].value.logo
    );
    assert!(result.programmes[0].icon.is_none(), "event programme icon must be None: {:?}", result.programmes[0].icon);
    assert!(result.programmes.len() > 1, "expected pregame/postgame filler programmes");
    assert!(
        result.programmes.iter().skip(1).all(|programme| programme.icon.is_none()),
        "filler programme icons must be None"
    );

    // A relative away logo is skipped too; the league logo follows.
    seed_event_with_logos(NOW + 1800, Some("logos/home.png"), Some("logos/away.png"));
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");
    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels[0].value.logo, crate::templates::league_info::league_logo("nfl"));
    assert!(!result.channels[0].value.logo.is_empty());

    // An absolute home logo wins ahead of the league logo.
    seed_event_with_logos(NOW + 1800, Some("https://cdn.example/home.png"), Some("https://cdn.example/away.png"));
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");
    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels[0].value.logo, "https://cdn.example/home.png");

    // With no team logos, an unknown league leaves the channel logo empty.
    let settings = base_settings("");
    let mut unknown = event("evt-unknown", NOW + 1800);
    unknown.league = "nope-league".to_string();
    unknown.home.logo_url = None;
    unknown.away.logo_url = None;
    let planned = feed_channel(unknown, None, None);
    assert_eq!(
        super::Renderer::new(&settings, &settings.lifecycle(), chrono_tz::Tz::UTC, NOW).channel_logo(&planned),
        None
    );

    // An absolute feed-team logo wins ahead of the home logo.
    let mut feed_absolute = event("evt-feed-absolute", NOW + 1800);
    feed_absolute.home.logo_url = Some("https://cdn.example/home.png".to_string());
    feed_absolute.away.logo_url = Some("https://cdn.example/away.png".to_string());
    let planned = feed_channel(feed_absolute, None, Some("8"));
    assert_eq!(
        super::Renderer::new(&settings, &settings.lifecycle(), chrono_tz::Tz::UTC, NOW).channel_logo(&planned),
        Some("https://cdn.example/away.png".to_string())
    );

    // A relative feed-team logo is skipped with an empty base URL; the home
    // logo follows.
    let mut feed_relative = event("evt-feed-relative", NOW + 1800);
    feed_relative.home.logo_url = Some("https://cdn.example/home.png".to_string());
    feed_relative.away.logo_url = Some("logos/away.png".to_string());
    let planned = feed_channel(feed_relative, None, Some("8"));
    assert_eq!(
        super::Renderer::new(&settings, &settings.lifecycle(), chrono_tz::Tz::UTC, NOW).channel_logo(&planned),
        Some("https://cdn.example/home.png".to_string())
    );
}

#[test]
fn configured_art_base_url_resolves_starter_channel_logo_and_programme_art() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings(r#""templates":{"art_base_url":"https://art.example"}"#);
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");

    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert!(result.channels[0].value.logo.starts_with("https://art.example/"), "{}", result.channels[0].value.logo);
    assert!(result.programmes.len() > 1);
    assert!(
        result.programmes[0].icon.as_deref().is_some_and(|icon| icon.starts_with("https://art.example/")),
        "{:?}",
        result.programmes[0].icon
    );
    assert!(
        result
            .programmes
            .iter()
            .skip(1)
            .all(|programme| programme.icon.as_ref().is_some_and(|icon| icon.starts_with("https://art.example/"))),
        "filler programme icons must resolve under the base URL"
    );
}

#[test]
fn absolute_art_in_a_custom_template_passes_through_with_an_empty_art_base_url() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings(
        r#""templates":{
            "assignments":[{"template":"Custom","leagues":["nfl"]}],
            "items":[{
                "name":"Custom",
                "template_type":"event",
                "program_art_url":"https://cdn.example/cover.png",
                "event_channel_logo_url":"https://cdn.example/logo.png",
                "pregame_enabled":true,
                "postgame_enabled":false,
                "pregame_fallback":{"title":"Coming up","subtitle":"Pregame","description":"","art_url":"https://cdn.example/pregame.png"}
            }]
        }"#,
    );
    on_playlist_loaded(&settings, "Provider A", &two_streams()).expect("the hook succeeds");

    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels[0].value.logo, "https://cdn.example/logo.png");
    assert_eq!(result.programmes[0].icon.as_deref(), Some("https://cdn.example/cover.png"));
    assert!(result.programmes.len() > 1);
    assert!(
        result
            .programmes
            .iter()
            .skip(1)
            .all(|programme| programme.icon.as_deref() == Some("https://cdn.example/pregame.png")),
        "filler programme icons must stay absolute"
    );
}

/// A provider slot: its stream id stays while the event in its name changes.
fn slot(id: &str, name: &str) -> Channel { channel(0, id, name, "Sports", ItemType::Live) }

#[test]
fn a_waiting_channel_lets_go_of_a_slot_that_carries_another_event() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let game = format!("{AWAY} at {HOME}");
    on_playlist_loaded(&settings, "Provider A", &[slot("10", &game)]).expect("the hook succeeds");
    assert_eq!(reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds").channels.len(), 1);

    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 1), &[slot("10", "Stonehill vs. Notre Dame")])
        .expect("the hook succeeds");
    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert!(result.channels.is_empty(), "the only slot shows another event now");
}

#[test]
fn a_live_channel_lets_go_of_a_slot_that_carries_another_event() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW - 1800);
    let settings = base_settings("");
    let game = format!("{AWAY} at {HOME}");
    on_playlist_loaded(&settings, "Provider A", &[slot("10", &game)]).expect("the hook succeeds");
    reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");

    // The provider moves the game to slot 12 and gives slot 10 to another event.
    let moved = [slot("10", "USC vs. Wisconsin"), slot("12", &game)];
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 1), &moved).expect("the hook succeeds");
    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    let urls: Vec<&str> = result.channels.iter().map(|channel| channel.value.url.as_str()).collect();
    assert_eq!(urls, ["https://provider.example/12.ts"], "the pin does not hold the old slot");
}

#[test]
fn a_slot_whose_new_name_is_excluded_is_let_go_too() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW - 1800);
    let settings = base_settings("");
    let game = format!("{AWAY} at {HOME}");
    on_playlist_loaded(&settings, "Provider A", &[slot("10", &game)]).expect("the hook succeeds");
    reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");

    // The group filter leaves the slot out: the source no longer lists it, the provider still does.
    let mut other = slot("10", "USC vs. Wisconsin");
    other.group = "Movies".to_string();
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 1), &[other]).expect("the hook succeeds");
    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert!(result.channels.is_empty(), "the slot is not the game any more");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    assert!(report.streams.is_empty(), "a stream outside the source is not matched");
}

#[test]
fn a_cut_pass_examines_renamed_streams_first_and_trusts_no_row_of_an_old_name() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let game = format!("{AWAY} at {HOME}");
    let before = [slot("10", "Feed A"), slot("11", "Feed B"), slot("12", &game), slot("13", &game)];
    on_playlist_loaded(&settings, "Provider A", &before).expect("the hook succeeds");

    // Two slots change; the pass has room for one stream.
    let after = [slot("10", "Feed A"), slot("11", "Feed B"), slot("12", "Boxing"), slot("13", "Darts")];
    on_playlist_loaded_batch_with_limits(&settings, "Provider A", batch(2, 0, 1), &after, 1, 4, INVENTORY_BUDGET_SECS)
        .expect("the hook succeeds");
    let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
    let row = |key: &str| report.streams.iter().find(|record| record.stream_key == key).expect("the row exists");
    assert_eq!(row("12").stream_name, "Boxing", "a renamed stream goes first");
    assert_eq!(row("13").stream_name, game, "the bound left this one for the next pass");
    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert!(result.channels.is_empty(), "a row of an old name says nothing about the slot now");
}

#[test]
fn a_listed_copy_of_a_held_stream_wins_over_a_filtered_one() {
    let game = format!("{AWAY} at {HOME}");
    let listed = slot("10", &game);
    let mut filtered = slot("10", "USC vs. Wisconsin");
    filtered.group = "Movies".to_string();
    let one = |a: &Channel, b: &Channel| vec![vec![a.clone(), b.clone()]];
    let two = |a: &Channel, b: &Channel| vec![vec![a.clone()], vec![b.clone()]];
    for batches in [one(&listed, &filtered), one(&filtered, &listed), two(&listed, &filtered), two(&filtered, &listed)]
    {
        mock::reset();
        mock::set_now(NOW);
        seed_event(NOW + 1800);
        let settings = base_settings("");
        on_playlist_loaded(&settings, "Provider A", std::slice::from_ref(&listed)).expect("the hook succeeds");
        reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");

        let count = u32::try_from(batches.len()).expect("a small count");
        for (index, channels) in (0..count).zip(&batches) {
            on_playlist_loaded_batch(&settings, "Provider A", batch(2, index, count), channels)
                .expect("the hook succeeds");
        }
        let stored = inventory::load("Provider A").expect("the inventory reads").expect("the inventory exists");
        assert_eq!(stored.len(), 1);
        assert!(!stored[0].excluded, "the listed copy is the stream");
        let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
        assert_eq!(result.channels.len(), 1);
    }
}

#[test]
fn a_renamed_stream_of_the_same_event_stays_pinned_first() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW - 1800);
    let settings = base_settings("");
    let game = format!("{AWAY} at {HOME}");
    on_playlist_loaded(&settings, "Provider A", &[slot("20", &game)]).expect("the hook succeeds");
    reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    let both = [slot("10", &game), slot("20", &game)];
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 1), &both).expect("the hook succeeds");
    let pinned = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(pinned.channels[0].value.url, "https://provider.example/20.ts");

    let renamed = [slot("10", &game), slot("20", &format!("LIVE | {game}"))];
    on_playlist_loaded_batch(&settings, "Provider A", batch(3, 0, 1), &renamed).expect("the hook succeeds");
    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels[0].value.url, "https://provider.example/20.ts", "the stream does not change mid-game");
}

#[test]
fn a_corrected_stream_survives_a_new_name_and_the_filter() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW - 1800);
    let settings = base_settings("");
    crate::state::user::set_correction("Provider A", "20", Some("evt-1")).expect("the correction is stored");
    on_playlist_loaded(&settings, "Provider A", &[slot("20", "Random Feed")]).expect("the hook succeeds");
    assert_eq!(reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds").channels.len(), 1);

    let mut renamed = slot("20", "Another Feed");
    renamed.group = "Movies".to_string();
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 1), &[renamed]).expect("the hook succeeds");
    let result = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(result.channels.len(), 1, "the user's choice holds whatever the name is");
}

#[test]
fn an_excluded_held_stream_renamed_after_pruning_queues_one_follow_up_and_stops_after_release() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW - 1800);
    let settings = base_settings(r#""auto_update":true"#);
    let game = format!("{AWAY} at {HOME}");
    on_playlist_loaded(&settings, "Provider A", &[slot("10", &game)]).expect("pass 1 succeeds");
    let first_jobs = mock::job_requests().len();
    assert_eq!(reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds").channels.len(), 1);

    // Move the slot to an excluded group while keeping its name: its report row is pruned,
    // but the channel still retains the member.
    let mut excluded_same = slot("10", &game);
    excluded_same.group = "Movies".to_string();
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 1), &[excluded_same]).expect("pass 2 succeeds");
    let jobs_after_exclude = mock::job_requests().len();
    assert_eq!(reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds").channels.len(), 1);
    assert_eq!(crate::pipeline::loaded::inventory_len("Provider A"), 0, "excluded rows do not count as listed");

    // Now rename the still-excluded slot: follow-up must queue one update so reconcile releases it.
    let mut excluded_renamed = slot("10", "USC vs. Wisconsin");
    excluded_renamed.group = "Movies".to_string();
    on_playlist_loaded_batch(&settings, "Provider A", batch(3, 0, 1), std::slice::from_ref(&excluded_renamed))
        .expect("pass 3 succeeds");
    assert_eq!(
        mock::job_requests().len(),
        jobs_after_exclude + 1,
        "renaming the excluded held stream queues a rebuild"
    );
    assert!(first_jobs >= 1);
    assert!(reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds").channels.is_empty());

    // After release, another identical pass must not queue a second update.
    let jobs_after_release = mock::job_requests().len();
    on_playlist_loaded_batch(&settings, "Provider A", batch(4, 0, 1), &[excluded_renamed]).expect("pass 4 succeeds");
    assert_eq!(mock::job_requests().len(), jobs_after_release, "no extra update queues after release");
}

#[test]
fn a_repeatedly_renamed_stream_does_not_starve_an_unchanged_stream() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let mut examined_1 = 0usize;
    for pass in 1_u64..=6 {
        let streams = [slot("10", &format!("Rotating Feed {pass}")), slot("11", "Stable Feed")];
        on_playlist_loaded_batch_with_limits(
            &settings,
            "Provider A",
            batch(pass, 0, 1),
            &streams,
            1,
            4,
            INVENTORY_BUDGET_SECS,
        )
        .expect("the hook succeeds");
        let report = matches::load("Provider A").expect("the report reads").expect("the report exists");
        if report.streams.iter().any(|row| row.stream_key == "11" && row.last_pass == pass) {
            examined_1 += 1;
        }
    }
    assert!(examined_1 >= 2, "stream 11 must make progress across passes, got {examined_1}");
}

#[test]
fn an_interleaved_batch_advances_the_unchanged_cursor() {
    use crate::pipeline::loaded::cursor_key;

    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW + 1800);
    let settings = base_settings("");
    let before: Vec<Channel> = (0..8).map(|i| slot(&format!("{}", 10 + i), &format!("Feed {i}"))).collect();
    on_playlist_loaded(&settings, "Provider A", &before).expect("pass 1 succeeds");

    // Rename the first 6 streams and keep the last 2 unchanged; with max_streams=4,
    // the 3:1 interleave examines 3 renamed + 1 unchanged (index 6), so cursor advances to 7.
    let mut after = before.clone();
    for (i, channel) in after.iter_mut().take(6).enumerate() {
        channel.name = format!("Renamed {i}");
    }
    on_playlist_loaded_batch_with_limits(&settings, "Provider A", batch(2, 0, 1), &after, 4, 4, INVENTORY_BUDGET_SECS)
        .expect("pass 2 succeeds");
    assert_eq!(
        serde_json::from_slice::<usize>(&mock::kv_snapshot()[&cursor_key("Provider A", 0)]).expect("the cursor reads"),
        7,
        "cursor must advance past the examined unchanged stream"
    );
}

#[test]
fn a_released_channel_frees_its_number_while_a_moved_live_event_keeps_it() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW - 1800);
    let settings = base_settings("");
    let game = format!("{AWAY} at {HOME}");
    on_playlist_loaded(&settings, "Provider A", &[slot("10", &game)]).expect("the hook succeeds");
    let first = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(first.channels.len(), 1);
    let number = first.channels[0].value.chno;

    // Moving to a new slot keeps the sticky channel number.
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 1), &[slot("10", "Other"), slot("12", &game)])
        .expect("the hook succeeds");
    let moved = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert_eq!(moved.channels.len(), 1);
    assert_eq!(moved.channels[0].value.url, "https://provider.example/12.ts");
    assert_eq!(moved.channels[0].value.chno, number, "a moved live event keeps its number");

    // Releasing the only slot removes the channel cleanly without a spurious warning.
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW - 1800);
    on_playlist_loaded(&settings, "Provider A", &[slot("10", &game)]).expect("the hook succeeds");
    let _ = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 1), &[slot("10", "Other Event")])
        .expect("the hook succeeds");
    let released = reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds");
    assert!(released.channels.is_empty());
    assert!(
        mock::logs().iter().all(|line| !line.message.contains("has no stream left to play")),
        "releasing a channel should not log a missing-stream warning: {:?}",
        mock::logs()
    );
    let state = crate::state::plans::load("target", "Main TV").expect("the plan reads").expect("the plan exists");
    assert!(state.channels.is_empty(), "the released channel leaves the stored plan");
}

#[test]
fn an_excluded_id_less_held_stream_is_recorded_under_its_name_key() {
    mock::reset();
    mock::set_now(NOW);
    seed_event(NOW - 1800);
    let settings = base_settings("");
    let game = format!("{AWAY} at {HOME}");
    on_playlist_loaded(&settings, "Provider A", &[slot("", &game)]).expect("the hook succeeds");
    assert_eq!(reconcile(&settings, &request("Main TV")).expect("the reconcile succeeds").channels.len(), 1);

    let mut excluded = slot("", &game);
    excluded.group = "Movies".to_string();
    on_playlist_loaded_batch(&settings, "Provider A", batch(2, 0, 1), &[excluded]).expect("the hook succeeds");
    let stored = inventory::load("Provider A").expect("the inventory reads").expect("the inventory exists");
    assert_eq!(stored.len(), 1);
    assert_eq!(stored[0].stream_key, format!("name:{game}"));
    assert!(stored[0].excluded, "the excluded id-less held stream must be recorded under its name key");
}
