use super::{
    group_playback_support::{
        disable_burst, first_keyframe_pcr, has_pid, member_pcr_gop, member_ts, read_body_until, GroupPlaybackEnv,
    },
    support::{create_test_fingerprint, FakeOriginMode},
};
use crate::api::endpoints::v1_api_playlist::{playlist_recording_stream, RecordingStreamQuery};
use axum::response::IntoResponse;
use futures::StreamExt;
use shared::{
    model::{EventMessage, FailoverGroupRuntimeConfig, SwitchReason},
    utils::Internable,
};
use std::{sync::Arc, time::Duration};
use tuliprox_core::model::ProviderCloseReason;

const SOLIS_PID: u16 = 0x100;
const KORATH_PID: u16 = 0x200;

fn runtime_selection(no_data_timeout_secs: u64, max_outage_secs: u64) -> FailoverGroupRuntimeConfig {
    FailoverGroupRuntimeConfig { no_data_timeout_secs, max_outage_secs, ..FailoverGroupRuntimeConfig::default() }
}

async fn wait_until(timeout: Duration, condition: impl Fn() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    while !condition() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

fn input_slots(env: &GroupPlaybackEnv, input: &str) -> usize {
    env.app_state.active_provider.active_connections().unwrap_or_default().get(input).copied().unwrap_or_default()
}

#[tokio::test]
async fn switches_member_on_upstream_eof_without_client_reconnect() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    let (body, ended) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, KORATH_PID)).await;
    assert!(!ended, "the client body stays open across the switch");
    assert!(has_pid(&body, SOLIS_PID) && has_pid(&body, KORATH_PID));
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 1));
}

fn clip_ts_max_64mb_config() -> tuliprox_core::model::ClipDetectionConfig {
    tuliprox_core::model::ClipDetectionConfig {
        rules: vec![tuliprox_core::model::ClipDetectionRule {
            filter: None,
            conditions: vec![
                tuliprox_core::model::ClipCondition::ContentLength { min: None, max: Some(64 * 1024 * 1024) },
                tuliprox_core::model::ClipCondition::Payload(shared::model::ClipPayload::Ts),
            ],
        }],
    }
}

#[tokio::test]
async fn a_live_member_answered_with_a_clip_file_is_skipped_before_the_client_gets_data() {
    for shared in [false, true] {
        let clip = FakeOriginMode::Body { content_type: "video/mp2t".to_string(), bytes: member_ts(SOLIS_PID, 40) };
        let builder = GroupPlaybackEnv::builder(&["solis", "korath"])
            .with_qos("solis", 1, 95)
            .clip_detection("solis", clip_ts_max_64mb_config())
            .origin_mode("solis", clip)
            .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)));
        let env = if shared { builder.share_ts() } else { builder }.build().await;
        disable_burst(&env);
        let response = env.get_xtream_live(env.group_vid).await;
        assert_eq!(response.status(), 200);
        assert!(!response.headers().contains_key(axum::http::header::CONTENT_LENGTH));
        let (body, ended) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, KORATH_PID)).await;
        assert!(!ended && has_pid(&body, KORATH_PID) && !has_pid(&body, SOLIS_PID));
        assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 1));
    }
}

#[tokio::test]
async fn a_live_member_with_content_length_is_not_failed_without_clip_rules() {
    let body = FakeOriginMode::Body { content_type: "video/mp2t".to_string(), bytes: member_ts(SOLIS_PID, 40) };
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .origin_mode("solis", body)
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    assert!(!response.headers().contains_key(axum::http::header::CONTENT_LENGTH));
    let (body, _ended) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, SOLIS_PID)).await;
    assert!(has_pid(&body, SOLIS_PID), "member without clip rules must not be failed at open");
    assert_eq!(env.origin_hits("solis"), 1);
    assert_eq!(env.origin_hits("korath"), 0);
}

#[tokio::test]
async fn mixed_input_failover_group_applies_active_members_clip_rules() {
    let clip_a = FakeOriginMode::Body { content_type: "video/mp2t".to_string(), bytes: member_ts(SOLIS_PID, 40) };
    let body_b = FakeOriginMode::Body { content_type: "video/mp2t".to_string(), bytes: member_ts(KORATH_PID, 40) };
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .clip_detection("solis", clip_ts_max_64mb_config())
        .origin_mode("solis", clip_a)
        .origin_mode("korath", body_b)
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    assert!(!response.headers().contains_key(axum::http::header::CONTENT_LENGTH));
    let (body, _ended) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, KORATH_PID)).await;
    assert!(has_pid(&body, KORATH_PID) && !has_pid(&body, SOLIS_PID));
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 1));
}

fn clip_header_regex_config(name: &str, pattern: &str) -> tuliprox_core::model::ClipDetectionConfig {
    let regex = Arc::new(regex::Regex::new(pattern).expect("regex"));
    tuliprox_core::model::ClipDetectionConfig {
        rules: vec![tuliprox_core::model::ClipDetectionRule {
            filter: None,
            conditions: vec![tuliprox_core::model::ClipCondition::Header {
                name: name.to_string(),
                matcher: tuliprox_core::model::ClipHeaderMatcher::Regex(regex),
            }],
        }],
    }
}

fn clip_header_absent_config(name: &str) -> tuliprox_core::model::ClipDetectionConfig {
    tuliprox_core::model::ClipDetectionConfig {
        rules: vec![tuliprox_core::model::ClipDetectionRule {
            filter: None,
            conditions: vec![tuliprox_core::model::ClipCondition::Header {
                name: name.to_string(),
                matcher: tuliprox_core::model::ClipHeaderMatcher::Present(false),
            }],
        }],
    }
}

#[tokio::test]
async fn a_live_member_with_unfiltered_provider_header_is_failed_by_header_regex() {
    let clip = FakeOriginMode::BodyWithHeaders {
        content_type: "video/mp2t".to_string(),
        headers: vec![("Server".to_string(), "nginx/1.24".to_string())],
        bytes: member_ts(SOLIS_PID, 40),
    };
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .clip_detection("solis", clip_header_regex_config("server", "^nginx"))
        .origin_mode("solis", clip)
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    let (body, _ended) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, KORATH_PID)).await;
    assert!(has_pid(&body, KORATH_PID) && !has_pid(&body, SOLIS_PID));
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 1));
}

#[tokio::test]
async fn a_live_member_sending_server_header_is_not_failed_by_absent_header_rule() {
    let body = FakeOriginMode::BodyWithHeaders {
        content_type: "video/mp2t".to_string(),
        headers: vec![("Server".to_string(), "nginx/1.24".to_string())],
        bytes: member_ts(SOLIS_PID, 40),
    };
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .clip_detection("solis", clip_header_absent_config("server"))
        .origin_mode("solis", body)
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    let (body, _ended) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, SOLIS_PID)).await;
    assert!(has_pid(&body, SOLIS_PID));
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 0));
}

#[tokio::test]
async fn a_live_member_filter_matches_member_group_instead_of_group_entry_group() {
    let filter = shared::foundation::get_filter("Group ~ \"A Sports\"", None).expect("filter");
    let cfg = tuliprox_core::model::ClipDetectionConfig {
        rules: vec![tuliprox_core::model::ClipDetectionRule {
            filter: Some(Arc::new(filter)),
            conditions: vec![tuliprox_core::model::ClipCondition::Payload(shared::model::ClipPayload::Ts)],
        }],
    };
    let clip = FakeOriginMode::Body { content_type: "video/mp2t".to_string(), bytes: member_ts(SOLIS_PID, 40) };
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .group_name("Mixed")
        .with_member_groups(&[Some("A Sports"), Some("B News")])
        .clip_detection("solis", cfg)
        .origin_mode("solis", clip)
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    let (body, _ended) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, KORATH_PID)).await;
    assert!(has_pid(&body, KORATH_PID) && !has_pid(&body, SOLIS_PID));
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 1));
}

#[tokio::test]
async fn a_live_hls_member_with_matching_content_length_rule_is_not_failed() {
    let cfg = tuliprox_core::model::ClipDetectionConfig {
        rules: vec![tuliprox_core::model::ClipDetectionRule {
            filter: None,
            conditions: vec![tuliprox_core::model::ClipCondition::ContentLength {
                min: None,
                max: Some(64 * 1024 * 1024),
            }],
        }],
    };
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .hls()
        .with_qos("solis", 1, 95)
        .clip_detection("solis", cfg)
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 0));
}

/// Opens the group channel the way the recording worker does: with a slot reserved on `input`.
/// Returns the response and the worker's own handle of that slot.
async fn record_group(
    env: &GroupPlaybackEnv,
    input: &str,
) -> (axum::response::Response, tuliprox_core::model::ProviderHandle) {
    let reserved =
        env.app_state.active_provider.acquire_connection_for_download(&input.intern(), 5).expect("reserved slot");
    let token = crate::auth::create_access_token(
        &env.app_state.app_config.access_token_secret,
        60,
        crate::auth::scope::INTERNAL_PLAYER,
    );
    let response = playlist_recording_stream(
        create_test_fingerprint(([127, 0, 0, 1], 55_333).into()),
        axum::http::Method::GET,
        axum::extract::Path((token, "live".to_string(), env.group_vid)),
        axum::extract::Query(RecordingStreamQuery {
            target_name: env.target.name.clone(),
            input_name: input.to_string(),
            provider_allocation_id: Some(reserved.allocation_id),
            join_shared: None,
            priority: Some(5),
        }),
        axum::extract::State(Arc::clone(&env.app_state)),
        axum::http::HeaderMap::new(),
    )
    .await
    .into_response();
    (response, reserved)
}

#[tokio::test]
async fn a_recording_switches_member_and_still_reports_a_preemption() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .max_connections("korath", 1)
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let (response, reserved) = record_group(&env, "solis").await;
    assert_eq!(response.status(), 200);
    let mut body = response.into_body().into_data_stream();
    let mut read = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), async {
        while !has_pid(&read, KORATH_PID) {
            read.extend_from_slice(&body.next().await.expect("the recording goes on").expect("chunk"));
        }
    })
    .await
    .expect("the recording reaches the second member");
    assert!(has_pid(&read, SOLIS_PID));
    assert_ne!(reserved.get_close_reason(), ProviderCloseReason::PriorityPreempted);

    // A viewer with a better priority takes the only slot of the member the recording moved to.
    let drain = tokio::spawn(async move { while body.next().await.is_some() {} });
    let viewer = env
        .app_state
        .active_provider
        .acquire_connection_with_lease_for_session_await(
            &"korath".intern(),
            &([127, 0, 0, 1], 55_334).into(),
            false,
            0,
            crate::api::model::ConnectionKind::Normal,
            None,
        )
        .await;
    assert!(viewer.is_some(), "the viewer gets the slot");
    assert_eq!(reserved.get_close_reason(), ProviderCloseReason::PriorityPreempted, "the worker sees the preemption");
    tokio::time::timeout(Duration::from_secs(5), drain).await.expect("the recording body ends").expect("drained");
}

#[tokio::test]
async fn a_recording_can_be_served_by_the_slot_of_another_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    let inputs =
        env.app_state.recording.capacity.inputs_for_recording(&env.target.name, &"solis".intern(), env.group_vid).await;
    assert_eq!(inputs, ["solis".intern(), "korath".intern()]);

    let (response, _reserved) = record_group(&env, "korath").await;
    assert_eq!(response.status(), 200);
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (0, 1));
}

#[tokio::test]
async fn recording_headers_missing_on_one_member_rule_out_sharing_for_the_whole_group() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
    let app_config = &env.app_state.app_config;
    let mut config = app_config.config.load().as_ref().clone();
    let mut recording = tuliprox_core::model::RecordingConfig::from(&shared::model::RecordingConfigDto::default());
    recording.headers = std::collections::HashMap::from([("X-Custom-Rec".to_string(), "value".to_string())]);
    let mut video = config
        .video
        .clone()
        .unwrap_or_else(|| tuliprox_core::model::VideoConfig::from(&shared::model::VideoConfigDto::default()));
    video.recording = Some(recording);
    config.video = Some(video);
    app_config.config.store(Arc::new(config));
    let set_header = |names: &[&str]| {
        let mut sources = app_config.sources.load().as_ref().clone();
        for input in &mut sources.inputs {
            if names.contains(&input.name.as_ref()) {
                for name in ["x-custom-rec", "user-agent"] {
                    Arc::make_mut(input).headers.insert(name.to_string(), "own".to_string());
                }
            }
        }
        app_config.sources.store(Arc::new(sources));
    };
    let classified = tuliprox_repository::classify_virtual_id(
        app_config,
        &env.app_state.playlists,
        &env.target,
        shared::model::VirtualId::new(env.group_vid),
    )
    .await;
    let source = crate::api::api_utils::PlaybackSource::Group {
        group: Arc::clone(classified.group().expect("group")),
        mode: tuliprox_session::failover_group::SelectionMode::Live,
        prefer: Some(0),
        member_requested: false,
    };
    let differ = || crate::api::api_utils::auth::recording_headers_differ_for_source(app_config, &source);

    set_header(&["solis"]);
    assert!(differ(), "korath still gets an extra header");
    set_header(&["korath"]);
    assert!(!differ(), "no member gets an extra header");
}

#[tokio::test]
async fn a_recording_on_a_removed_input_gets_no_failover_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
    let inputs =
        env.app_state.recording.capacity.inputs_for_recording(&env.target.name, &"gone".intern(), env.group_vid).await;
    assert_eq!(inputs, Vec::<Arc<str>>::new(), "failover must not resurrect a removed input on another member");
}

#[tokio::test]
async fn a_recording_fetched_through_an_alias_keeps_its_input() {
    let env = GroupPlaybackEnv::builder(&["solis"]).alias("solis", "solis_b").build().await;
    let inputs =
        env.app_state.recording.capacity.inputs_for_recording(&env.target.name, &"solis_b".intern(), u32::MAX).await;
    assert_eq!(inputs, ["solis_b".intern()]);
}

#[tokio::test]
async fn a_recording_never_moves_to_a_member_in_maintenance_or_records_a_notice() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).origin_status("solis", 503).build().await;
    env.app_state.maintenance.add("korath", None, 1).await.expect("maintenance");
    let (response, _reserved) = record_group(&env, "solis").await;
    assert_eq!(response.status(), 503);
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 0));
}

#[tokio::test]
async fn a_recording_without_a_member_left_ends_without_the_notice_video() {
    const MEMBER_PID: u16 = 0x150;
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .channel_unavailable_video()
        .with_failover(no_flap_guard(8, 2))
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(MEMBER_PID, 10)))
        .origin_mode("korath", FakeOriginMode::Status(503))
        .build()
        .await;
    disable_burst(&env);
    let (response, _reserved) = record_group(&env, "solis").await;
    assert_eq!(response.status(), 200);
    // The same case shows a viewer the video, see `failed_switch_shows_channel_unavailable_video`.
    let (body, ended) = read_body_until(response, Duration::from_secs(8), |read| has_pid(read, 0x100)).await;
    assert!(has_pid(&body, MEMBER_PID));
    assert!(ended && !has_pid(&body, 0x100), "the recording ends with the last member");
}

#[tokio::test]
async fn switches_member_on_stall() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .with_failover(runtime_selection(1, 20))
        .origin_mode("solis", FakeOriginMode::TsThenStall(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    let (body, ended) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, KORATH_PID)).await;
    assert!(!ended);
    assert!(has_pid(&body, KORATH_PID));
}

#[tokio::test]
async fn provider_slot_released_on_switch() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, ended) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, KORATH_PID)).await;
    assert!(!ended);
    assert!(
        wait_until(Duration::from_secs(2), || input_slots(&env, "solis") == 0 && input_slots(&env, "korath") == 1)
            .await
    );
}

#[tokio::test]
async fn runtime_budget_exhausted_ends_with_channel_unavailable() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_failover(runtime_selection(8, 2))
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 10)))
        .origin_mode("korath", FakeOriginMode::FixedBytes(member_ts(KORATH_PID, 10)))
        .build()
        .await;
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, ended) = read_body_until(response, Duration::from_secs(8), |_| false).await;
    assert!(ended, "the body ends once the switch budget is spent");
    assert!(wait_until(Duration::from_secs(2), || env.slots_in_use() == 0).await);
}

#[tokio::test]
async fn runtime_switch_does_not_use_grace() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .with_failover(runtime_selection(8, 2))
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let _korath_full = env.hold("korath", 0);
    let response = env.get_xtream_live(env.group_vid).await;
    let (body, ended) = read_body_until(response, Duration::from_secs(6), |_| false).await;
    assert!(ended);
    assert!(!has_pid(&body, KORATH_PID));
    assert_eq!(env.origin_hits("korath"), 0);
}

#[tokio::test]
async fn switch_emits_member_switched_event() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let mut events = env.app_state.event_manager.get_event_channel();
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, _) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, KORATH_PID)).await;
    let switched = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(EventMessage::FailoverGroupMemberSwitched { from_member_vid, to_member_vid, reason, .. }) =
                events.recv().await
            {
                return (from_member_vid, to_member_vid, reason);
            }
        }
    })
    .await
    .expect("switch event");
    assert_eq!(switched, (env.member_vid("solis"), env.member_vid("korath"), SwitchReason::UpstreamEof));
}

#[tokio::test]
async fn non_group_stream_eof_unchanged() {
    let plain = member_ts(SOLIS_PID, 10);
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .origin_mode("solis", FakeOriginMode::FixedBytes(plain.clone()))
        .build()
        .await;
    let response = env.get_xtream_live(env.plain_vid).await;
    let (body, ended) = read_body_until(response, Duration::from_secs(5), |_| false).await;
    assert!(ended);
    assert_eq!(body, plain);
    assert_eq!(env.origin_hits("korath"), 0);
}

#[tokio::test]
async fn switch_continues_at_pat_with_new_version() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    let (body, _) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, KORATH_PID)).await;
    let packets: Vec<&[u8]> = body.as_chunks::<188>().0.iter().map(<[u8; 188]>::as_slice).collect();
    let pid = |packet: &[u8]| (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]);
    let last_solis = packets.iter().rposition(|packet| pid(packet) == SOLIS_PID).expect("solis packets");
    let first_korath = packets.iter().position(|packet| pid(packet) == KORATH_PID).expect("korath packets");
    let between: Vec<u16> = packets[last_solis + 1..first_korath].iter().map(|packet| pid(packet)).collect();
    let splice = between.iter().position(|pid| *pid == 0).expect("PAT before the new member");
    assert!(between[..splice].iter().all(|pid| *pid == 0x1FFF), "only keep-alive null packets before the splice");
    assert_eq!(between[splice + 1], 0x1000, "PMT follows the PAT");
    let pat = packets[last_solis + 1 + splice];
    assert_eq!((pat[10] >> 1) & 0x1F, 1, "PAT version continues after the first member's version 0");
}

#[tokio::test]
async fn shared_group_stream_switches_member_and_moves_allocation() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .share_ts()
        .with_qos("solis", 1, 95)
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    let (body, ended) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, KORATH_PID)).await;
    assert!(!ended, "the shared subscriber keeps its response across the switch");
    assert!(has_pid(&body, KORATH_PID));
    assert!(
        wait_until(Duration::from_secs(2), || input_slots(&env, "solis") == 0 && input_slots(&env, "korath") == 1)
            .await
    );
}

#[tokio::test]
async fn group_stream_sleep_timer_ends_without_switch() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        // Only an end of the member body may trigger a switch; the paused clock would fire the
        // stall and underrun checks.
        .with_failover(FailoverGroupRuntimeConfig {
            no_data_timeout_secs: 0,
            slow_source_pct: 0,
            ..FailoverGroupRuntimeConfig::default()
        })
        .sleep_timer_mins(1)
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    tokio::time::pause();
    let (_body, ended) = read_body_until(response, Duration::from_secs(120), |_| false).await;
    assert!(ended, "the sleep timer ends the response");
    assert_eq!(env.origin_hits("korath"), 0, "the sleep timer triggers no switch");
    assert!(
        matches!(env.circuit("solis"), tuliprox_session::failover_group::CircuitView::Closed),
        "the sleep timer is no member failure"
    );
}

#[tokio::test]
async fn start_skips_member_whose_open_hangs() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .origin_mode("solis", FakeOriginMode::Silent)
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = tokio::time::timeout(Duration::from_secs(6), env.get_xtream_live(env.group_vid))
        .await
        .expect("the hanging open is bounded");
    let (body, _) = read_body_until(response, Duration::from_secs(3), |read| has_pid(read, KORATH_PID)).await;
    assert!(has_pid(&body, KORATH_PID));
}

#[tokio::test]
async fn runtime_switch_to_silent_member_respects_budget() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .with_failover(runtime_selection(8, 2))
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 10)))
        .origin_mode("korath", FakeOriginMode::Silent)
        .build()
        .await;
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, ended) = read_body_until(response, Duration::from_secs(6), |_| false).await;
    assert!(ended, "the switch budget bounds a member that never answers");
    assert!(wait_until(Duration::from_secs(2), || env.slots_in_use() == 0).await);
}

#[tokio::test]
async fn stall_after_spent_budget_ends_stream() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_failover(runtime_selection(1, 2))
        .origin_mode("solis", FakeOriginMode::TsThenStall(member_ts(SOLIS_PID, 10)))
        .origin_mode("korath", FakeOriginMode::TsThenStall(member_ts(KORATH_PID, 10)))
        .build()
        .await;
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, ended) = read_body_until(response, Duration::from_secs(8), |_| false).await;
    assert!(ended, "a stall after the spent budget ends the response");
    assert!(wait_until(Duration::from_secs(2), || env.slots_in_use() == 0).await);
}

#[tokio::test]
async fn retry_same_member_on_single_connection_account() {
    let selection = FailoverGroupRuntimeConfig {
        no_data_timeout_secs: 1,
        stable_after_secs: 1,
        same_source_retries: 1,
        max_outage_secs: 10,
        ..FailoverGroupRuntimeConfig::default()
    };
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .with_failover(selection)
        .max_connections("solis", 1)
        .origin_mode("solis", FakeOriginMode::TsThenStall(member_ts(SOLIS_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let _korath_full = env.hold("korath", 0);
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, ended) = read_body_until(response, Duration::from_secs(6), |_| env.origin_hits("solis") >= 2).await;
    assert!(!ended, "the stream waits for its own released slot instead of ending");
    assert_eq!(env.origin_hits("solis"), 2);
}

#[tokio::test]
async fn preempted_shared_group_member_does_not_fail_over() {
    use super::super::failover_group_runtime::{GroupFailoverContext, GroupFailoverDriver, GroupFailoverStream};
    use futures::StreamExt;

    let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
    let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
    let ctx = GroupFailoverContext {
        app_state: std::sync::Arc::clone(&env.app_state),
        target: std::sync::Arc::clone(&env.target),
        target_name: env.target.name.as_str().into(),
        group: std::sync::Arc::clone(&env.group_record),
        playback: shared::model::FailoverGroupsConfig::default().playback(None),
        user: (*user).clone(),
        fingerprint: super::support::create_test_fingerprint(std::net::SocketAddr::from(([127, 0, 0, 1], 12345))),
        req_headers: axum::http::HeaderMap::new(),
        session_token: "preempted-session".into(),
        connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
        connection_permission: shared::model::UserConnectionPermission::Allowed,
        share_stream: true,
        base_channel: shared::model::StreamChannel::default(),
        shared_key: Some("group:1:preempted".into()),
        recording_slot: None,
    };
    let slot = env
        .app_state
        .active_provider
        .acquire_connection(
            &"solis".into(),
            &std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            0,
            tuliprox_session::active_provider_manager::ConnectionKind::Normal,
        )
        .expect("solis slot");
    let slot =
        tuliprox_session::ManagedProviderHandle::new(std::sync::Arc::clone(&env.app_state.active_provider), slot);
    // The provider manager cancels this token when it preempts the slot.
    slot.handle().and_then(|handle| handle.cancel_token.as_ref()).expect("cancel token").cancel();
    let ended_body = futures::stream::empty().boxed();
    let mut stream = GroupFailoverStream::new(
        GroupFailoverDriver::new(std::sync::Arc::new(ctx), 0, shared::defaults::default_shared_burst_secs()),
        ended_body,
        Some(&slot),
    );
    let next = tokio::time::timeout(Duration::from_secs(2), stream.next()).await.expect("ends without a switch");
    assert!(next.is_none());
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (0, 0));
}

async fn session_provider(env: &GroupPlaybackEnv) -> String {
    env.app_state.active_users.bound_member_session_provider("viewer").await.map(|p| p.to_string()).unwrap_or_default()
}

#[tokio::test]
async fn group_session_provider_follows_selected_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("korath", 2, 95)
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, _) = read_body_until(response, Duration::from_secs(3), |read| has_pid(read, KORATH_PID)).await;
    assert_eq!(session_provider(&env).await, "korath");
}

#[tokio::test]
async fn group_session_provider_follows_runtime_switch() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, _) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, KORATH_PID)).await;
    assert_eq!(session_provider(&env).await, "korath");
}

fn no_flap_guard(no_data_timeout_secs: u64, max_outage_secs: u64) -> FailoverGroupRuntimeConfig {
    FailoverGroupRuntimeConfig { max_switches: 0, ..runtime_selection(no_data_timeout_secs, max_outage_secs) }
}

#[tokio::test]
async fn all_members_ending_quickly_are_bounded_by_budget_without_flap_guard() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_failover(no_flap_guard(8, 2))
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 10)))
        .origin_mode("korath", FakeOriginMode::FixedBytes(member_ts(KORATH_PID, 10)))
        .build()
        .await;
    let started = std::time::Instant::now();
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, ended) = read_body_until(response, Duration::from_secs(8), |_| false).await;
    assert!(ended, "the switch budget alone ends the response");
    assert!(started.elapsed() < Duration::from_secs(6), "ended after {:?}", started.elapsed());
}

#[tokio::test]
async fn all_members_stalling_are_bounded_by_budget_without_flap_guard() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_failover(no_flap_guard(1, 3))
        .origin_mode("solis", FakeOriginMode::TsThenStall(member_ts(SOLIS_PID, 10)))
        .origin_mode("korath", FakeOriginMode::TsThenStall(member_ts(KORATH_PID, 10)))
        .build()
        .await;
    let started = std::time::Instant::now();
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, ended) = read_body_until(response, Duration::from_secs(12), |_| false).await;
    assert!(ended, "the switch budget alone ends the response");
    assert!(started.elapsed() < Duration::from_secs(9), "ended after {:?}", started.elapsed());
}

#[tokio::test]
async fn switch_retries_failed_member_until_budget() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .with_failover(no_flap_guard(8, 8))
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 10)))
        .origin_mode("korath", FakeOriginMode::Silent)
        .build()
        .await;
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, ended) = read_body_until(response, Duration::from_secs(14), |_| false).await;
    assert!(ended);
    assert!(env.origin_hits("korath") >= 2, "korath tried {} times within the budget", env.origin_hits("korath"));
}

#[tokio::test]
async fn give_up_still_records_member_failure() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .with_failover(no_flap_guard(8, 0))
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 10)))
        .build()
        .await;
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, ended) = read_body_until(response, Duration::from_secs(5), |_| false).await;
    assert!(ended, "a spent budget ends the response at once");
    assert!(
        matches!(env.circuit("solis"), tuliprox_session::failover_group::CircuitView::Counting(1)),
        "the failure that ended the stream counts for the member"
    );
}

#[tokio::test]
async fn failed_switch_shows_channel_unavailable_video() {
    const MEMBER_PID: u16 = 0x150;
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .channel_unavailable_video()
        .with_failover(no_flap_guard(8, 2))
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(MEMBER_PID, 10)))
        .origin_mode("korath", FakeOriginMode::Status(503))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    // The fixture's video PID 0x100 shows the channel-unavailable clip.
    let (body, _) = read_body_until(response, Duration::from_secs(8), |read| has_pid(read, 0x100)).await;
    assert!(has_pid(&body, MEMBER_PID));
    assert!(has_pid(&body, 0x100), "the failed switch ends with the channel-unavailable video");
}

#[tokio::test]
async fn shared_switch_keeps_both_subscribers_and_rebinds_their_provider() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .share_ts()
        .with_qos("solis", 1, 95)
        .origin_mode("solis", FakeOriginMode::TsThenStall(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .with_failover(runtime_selection(1, 20))
        .build()
        .await;
    let first = env.get_xtream_live_from(env.group_vid, 12345).await;
    let second = env.get_xtream_live_from(env.group_vid, 12346).await;
    assert_eq!((first.status().as_u16(), second.status().as_u16()), (200, 200));
    let (one, two) = tokio::join!(
        read_body_until(first, Duration::from_secs(6), |read| has_pid(read, KORATH_PID)),
        read_body_until(second, Duration::from_secs(6), |read| has_pid(read, KORATH_PID))
    );
    assert!(has_pid(&one.0, KORATH_PID) && has_pid(&two.0, KORATH_PID), "both subscribers continue on korath");
    assert_eq!(env.origin_hits("solis"), 1, "one shared producer");
    let providers = env.app_state.active_users.stream_providers("viewer").await;
    assert_eq!(providers.len(), 2);
    assert!(providers.iter().all(|provider| provider.as_ref() == "korath"), "providers {providers:?}");
}

#[tokio::test]
async fn capacity_rejecting_member_is_opened_once_per_switch() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .with_failover(no_flap_guard(8, 4))
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 10)))
        .origin_mode("korath", FakeOriginMode::Status(429))
        .build()
        .await;
    let response = env.get_xtream_live(env.group_vid).await;
    let (_body, ended) = read_body_until(response, Duration::from_secs(10), |_| false).await;
    assert!(ended);
    // One open repeats the HTTP request itself (request retry, up to 3 requests); further rounds
    // of the switch must not open the member again.
    assert!(
        env.origin_hits("korath") <= 3,
        "a provider that reports no capacity is not asked again in the same switch ({} requests)",
        env.origin_hits("korath")
    );
}

#[tokio::test]
async fn disabled_failover_ends_stream_with_its_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .with_failover(FailoverGroupRuntimeConfig { enabled: false, ..FailoverGroupRuntimeConfig::default() })
        .origin_mode("solis", FakeOriginMode::FixedBytes(member_ts(SOLIS_PID, 10)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    disable_burst(&env);
    let response = env.get_xtream_live(env.group_vid).await;
    let (body, ended) = read_body_until(response, Duration::from_secs(5), |_| false).await;
    assert!(ended, "the response ends with its member");
    assert!(has_pid(&body, SOLIS_PID));
    assert!(!has_pid(&body, KORATH_PID), "no switch without failover");
    assert_eq!(env.origin_hits("korath"), 0);
}

#[tokio::test]
async fn default_burst_first_member_starts_at_first_rap() {
    let mut burst = Vec::new();
    for i in 0..=12 {
        burst.extend(member_pcr_gop(SOLIS_PID, i, 2));
    }
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .with_failover(runtime_selection(4, 20))
        .origin_mode("solis", FakeOriginMode::TsThenStall(burst))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    let (body, _ended) = read_body_until(response, Duration::from_secs(5), |read| has_pid(read, SOLIS_PID)).await;
    let gop0 = member_pcr_gop(SOLIS_PID, 0, 2);
    assert_eq!(&body[..188], &gop0[188..376], "starts at the first PAT");
    assert_eq!(first_keyframe_pcr(&body, SOLIS_PID), Some(0), "GOP 0 keyframe PCR is 0");
}

/// Starts the shared group stream of `env` and returns the `shared_burst_secs` it runs with.
async fn shared_group_burst_secs(env: &GroupPlaybackEnv) -> u64 {
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), 200);
    let key = super::super::failover_group::group_shared_key(env.target.id, env.group_vid);
    env.app_state.shared_stream_manager.get_shared_state(&key).await.expect("shared group stream").burst_secs()
}

#[tokio::test]
async fn shared_group_stream_uses_burst_secs_of_the_opened_member() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .share_ts()
        .with_qos("solis", 1, 95)
        .shared_burst_secs("solis", 4)
        .shared_burst_secs("korath", 6)
        .origin_status("solis", 403)
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    assert_eq!(shared_group_burst_secs(&env).await, 6);
    assert!(env.origin_hits("solis") > 0, "the first member was tried");
}

#[tokio::test]
async fn failover_group_burst_secs_replace_the_input_value() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .share_ts()
        .with_qos("solis", 1, 95)
        .shared_burst_secs("solis", 4)
        .with_failover_groups(shared::model::FailoverGroupsConfig {
            shared_burst_secs: Some(3),
            ..shared::model::FailoverGroupsConfig::default()
        })
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    assert_eq!(shared_group_burst_secs(&env).await, 3);
}

#[tokio::test]
async fn a_requested_member_gets_its_own_connection_while_the_group_plays_another_one() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .share_ts()
        .with_qos("solis", 1, 95)
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    let group = env.get_xtream_live_from(env.group_vid, 12345).await;
    assert_eq!(group.status(), 200);
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 0));

    let other = env.get_xtream_live_from(env.member_vid("korath"), 12346).await;
    assert_eq!(other.status(), 200);
    let (body, _) = read_body_until(other, Duration::from_secs(5), |read| has_pid(read, KORATH_PID)).await;
    assert!(has_pid(&body, KORATH_PID) && !has_pid(&body, SOLIS_PID), "only the requested member is played");
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 1));
    drop(group);
}

#[tokio::test]
async fn a_requested_member_joins_the_group_that_plays_it() {
    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .share_ts()
        .with_qos("solis", 1, 95)
        .origin_mode("solis", FakeOriginMode::TsStream(member_ts(SOLIS_PID, 40)))
        .origin_mode("korath", FakeOriginMode::TsStream(member_ts(KORATH_PID, 40)))
        .build()
        .await;
    let group = env.get_xtream_live_from(env.group_vid, 12345).await;
    assert_eq!(group.status(), 200);

    let same = env.get_xtream_live_from(env.member_vid("solis"), 12346).await;
    assert_eq!(same.status(), 200);
    assert_eq!((env.origin_hits("solis"), env.origin_hits("korath")), (1, 0));
    drop(group);
}

const AUDIO_PID: u16 = 0x101;
const PMT_PID: u16 = 0x1000;
const MIN_GAP_90KHZ: u64 = 3_600;

fn encode_ts_90khz(prefix: u8, ts: u64) -> [u8; 5] {
    [
        (prefix << 4) | (u8::try_from((ts >> 30) & 0x07).expect("bits") << 1) | 1,
        u8::try_from((ts >> 22) & 0xFF).expect("byte"),
        (u8::try_from((ts >> 15) & 0x7F).expect("bits") << 1) | 1,
        u8::try_from((ts >> 7) & 0xFF).expect("byte"),
        (u8::try_from(ts & 0x7F).expect("bits") << 1) | 1,
    ]
}

fn decode_ts_90khz(bytes: &[u8]) -> u64 {
    (((u64::from(bytes[0]) >> 1) & 0x07) << 30)
        | (u64::from(bytes[1]) << 22)
        | (((u64::from(bytes[2]) >> 1) & 0x7F) << 15)
        | (u64::from(bytes[3]) << 7)
        | ((u64::from(bytes[4]) >> 1) & 0x7F)
}

fn encode_pcr_27mhz(pcr: u64) -> [u8; 6] {
    let base = pcr / 300;
    let ext = pcr % 300;
    let b = |v: u64| u8::try_from(v & 0xFF).expect("byte");
    [b(base >> 25), b(base >> 17), b(base >> 9), b(base >> 1), b((base & 1) << 7) | 0x7E | b(ext >> 8), b(ext)]
}

fn decode_pcr_27mhz(packet: &[u8]) -> Option<u64> {
    let has_af = packet[3] & 0x20 != 0;
    if !has_af || packet[4] < 7 || packet[5] & 0x10 == 0 {
        return None;
    }
    let p = &packet[6..12];
    let base = (u64::from(p[0]) << 25)
        | (u64::from(p[1]) << 17)
        | (u64::from(p[2]) << 9)
        | (u64::from(p[3]) << 1)
        | (u64::from(p[4]) >> 7);
    let ext = ((u64::from(p[4]) & 1) << 8) | u64::from(p[5]);
    Some(base * 300 + ext)
}

fn test_psi_packet(pid: u16, cc: u8, mut body: Vec<u8>) -> Vec<u8> {
    let length = u8::try_from(body.len() - 3 + 4).expect("section len");
    body[1] = 0xB0;
    body[2] = length;
    let crc = tuliprox_mpegts::packet::mpeg2_crc32(&body);
    body.extend_from_slice(&crc.to_be_bytes());
    let mut pkt =
        vec![0x47, 0x40 | u8::try_from((pid >> 8) & 0x1F).expect("hi"), (pid & 0xFF) as u8, 0x10 | (cc & 0x0F), 0x00];
    pkt.extend_from_slice(&body);
    pkt.resize(188, 0xFF);
    pkt
}

fn build_member_ts_with_clocks(video_pid: u16, base_secs: u64, psi_cc: u8, video_cc: u8, audio_cc: u8) -> Vec<u8> {
    let v_hi = u8::try_from((video_pid >> 8) & 0x1F).expect("hi");
    let v_lo = (video_pid & 0xFF) as u8;
    let a_hi = u8::try_from((AUDIO_PID >> 8) & 0x1F).expect("hi");
    let a_lo = (AUDIO_PID & 0xFF) as u8;

    let pat = test_psi_packet(0, psi_cc, vec![0x00, 0, 0, 0x00, 0x01, 0xC1, 0x00, 0x00, 0x00, 0x01, 0xF0, 0x00]);
    let pmt = test_psi_packet(
        PMT_PID,
        psi_cc,
        vec![
            0x02,
            0,
            0,
            0x00,
            0x01,
            0xC1,
            0x00,
            0x00,
            0xE0 | v_hi,
            v_lo,
            0xF0,
            0x00,
            0x1B,
            0xE0 | v_hi,
            v_lo,
            0xF0,
            0x00,
            0x0F,
            0xE0 | a_hi,
            a_lo,
            0xF0,
            0x00,
        ],
    );

    let pcr_27mhz = base_secs * 27_000_000;
    let dts_90khz = base_secs * 90_000;
    let v_pts_90khz = dts_90khz + 9_000; // +100 ms
    let a_pts_90khz = dts_90khz + 4_500; // +50 ms

    let mut v_pes = vec![0x00, 0x00, 0x01, 0xE0, 0x00, 0x00, 0x80, 0xC0, 0x0A];
    v_pes.extend_from_slice(&encode_ts_90khz(0x03, v_pts_90khz));
    v_pes.extend_from_slice(&encode_ts_90khz(0x01, dts_90khz));
    v_pes.extend_from_slice(&[0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84]);
    let af_len = u8::try_from(183 - v_pes.len()).expect("af_len");
    let mut video = vec![0x47, 0x40 | v_hi, v_lo, 0x30 | (video_cc & 0x0F), af_len, 0x50];
    video.extend_from_slice(&encode_pcr_27mhz(pcr_27mhz));
    video.resize(5 + usize::from(af_len), 0xFF);
    video.extend_from_slice(&v_pes);
    assert_eq!(video.len(), 188);

    // Payload-only AAC audio PES (AFC == 0b01, no adaptation field).
    let mut audio = vec![0x47, 0x40 | a_hi, a_lo, 0x10 | (audio_cc & 0x0F)];
    audio.extend_from_slice(&[0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x80, 0x05]);
    audio.extend_from_slice(&encode_ts_90khz(0x02, a_pts_90khz));
    audio.extend_from_slice(&[0xFF, 0xF1, 0x50, 0x80, 0x02, 0x1F, 0xFC]);
    audio.resize(188, 0xAA);

    [pat, pmt, video, audio].concat()
}

fn ts_pid(packet: &[u8]) -> u16 { (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]) }
fn ts_afc(packet: &[u8]) -> u8 { (packet[3] >> 4) & 0b11 }
fn ts_cc(packet: &[u8]) -> u8 { packet[3] & 0x0F }
fn ts_discontinuity(packet: &[u8]) -> bool { packet[3] & 0x20 != 0 && packet[4] >= 1 && packet[5] & 0x80 != 0 }

fn ts_pes_pts_dts(packet: &[u8]) -> Option<(u64, Option<u64>)> {
    if packet[1] & 0x40 == 0 || packet[3] & 0x10 == 0 {
        return None;
    }
    let start = if packet[3] & 0x20 != 0 { 5 + usize::from(packet[4]) } else { 4 };
    let payload = packet.get(start..)?;
    if payload.len() < 14 || !payload.starts_with(&[0x00, 0x00, 0x01]) {
        return None;
    }
    match (payload[7] >> 6) & 0b11 {
        0b10 => Some((decode_ts_90khz(&payload[9..14]), None)),
        0b11 if payload.len() >= 19 => {
            Some((decode_ts_90khz(&payload[9..14]), Some(decode_ts_90khz(&payload[14..19]))))
        }
        _ => None,
    }
}

fn assert_spliced_ts_output(collected: &[u8]) {
    assert_eq!(collected.len() % 188, 0, "all output bytes are whole 188-byte TS packets");
    let pkts: Vec<&[u8]> = collected.as_chunks::<188>().0.iter().map(<[u8; 188]>::as_slice).collect();
    assert!(pkts.iter().all(|p| p[0] == 0x47), "every packet starts with sync byte 0x47");

    let last_solis = pkts.iter().rposition(|p| ts_pid(p) == SOLIS_PID).expect("last solis packet");
    let first_korath = pkts.iter().position(|p| ts_pid(p) == KORATH_PID).expect("first korath packet");
    let splice_pat_pos = pkts[..first_korath].iter().rposition(|p| ts_pid(p) == 0).expect("PAT opens member 2");
    assert!(splice_pat_pos > last_solis, "member 2 PAT follows last solis packet");
    assert!(
        pkts[last_solis + 1..splice_pat_pos].iter().all(|p| matches!(ts_pid(p), AUDIO_PID | 0x1FFF)),
        "only trailing member 1 audio and null keepalive packets between last solis packet and member 2 PAT"
    );
    assert_eq!(ts_pid(pkts[splice_pat_pos + 1]), PMT_PID, "PMT follows PAT");
    assert_eq!((pkts[splice_pat_pos][10] >> 1) & 0x1F, 1, "PAT version bumped to 1");
    assert_eq!((pkts[splice_pat_pos + 1][10] >> 1) & 0x1F, 1, "PMT version bumped to 1");

    let pat_cc_before = pkts[..splice_pat_pos].iter().rev().find(|p| ts_pid(p) == 0).map(|p| ts_cc(p)).expect("m1 PAT");
    assert_eq!(ts_cc(pkts[splice_pat_pos]), (pat_cc_before + 1) & 0x0F, "PAT CC continuous across switch");
    let prev_map_cc =
        pkts[..splice_pat_pos].iter().rev().find(|p| ts_pid(p) == PMT_PID).map(|p| ts_cc(p)).expect("m1 PMT");
    assert_eq!(ts_cc(pkts[splice_pat_pos + 1]), (prev_map_cc + 1) & 0x0F, "PMT CC continuous across switch");

    let audio_cc_before =
        pkts[..splice_pat_pos].iter().rev().find(|p| ts_pid(p) == AUDIO_PID).map(|p| ts_cc(p)).expect("m1 audio");
    let post_audio_indices: Vec<usize> =
        (splice_pat_pos..pkts.len()).filter(|&i| ts_pid(pkts[i]) == AUDIO_PID).collect();
    assert!(post_audio_indices.len() >= 2, "marker packet plus payload audio packet");
    let marker = pkts[post_audio_indices[0]];
    let first_m2_audio = pkts[post_audio_indices[1]];
    assert!(ts_discontinuity(pkts[first_korath]), "first member 2 video/PCR packet sets discontinuity_indicator");
    assert_eq!(ts_afc(marker), 0b10, "prepended marker is adaptation-field-only");
    assert_eq!(marker[4], 183, "prepended marker adaptation field fills the packet");
    assert!(ts_discontinuity(marker), "prepended marker sets discontinuity_indicator");
    assert_eq!(ts_cc(marker), audio_cc_before, "marker CC matches outgoing audio baseline");
    assert_eq!(ts_afc(first_m2_audio), 0b01, "audio packet stays payload-only");
    assert!(!ts_discontinuity(first_m2_audio), "payload audio packet does not carry discontinuity_indicator");
    assert_eq!(ts_cc(first_m2_audio), (audio_cc_before + 1) & 0x0F, "audio CC continuous across switch");

    let m1_last_pcr_90khz =
        pkts[..splice_pat_pos].iter().rev().find_map(|p| decode_pcr_27mhz(p)).expect("m1 PCR") / 300;
    let m1_max_ts = pkts[..splice_pat_pos]
        .iter()
        .filter(|p| matches!(ts_pid(p), SOLIS_PID | AUDIO_PID))
        .filter_map(|p| ts_pes_pts_dts(p))
        .flat_map(|(pts, dts)| std::iter::once(pts).chain(dts))
        .max()
        .expect("m1 PTS/DTS");
    assert_eq!(m1_last_pcr_90khz, 100 * 90_000, "m1 PCR baseline");
    assert_eq!(m1_max_ts, 100 * 90_000 + 9_000, "m1 max TS baseline");

    let m2_pcr_90khz = decode_pcr_27mhz(pkts[first_korath]).expect("m2 PCR") / 300;
    let (m2_video_presentation, m2_video_decode) = ts_pes_pts_dts(pkts[first_korath]).expect("m2 video PTS/DTS");
    let m2_video_decode = m2_video_decode.expect("m2 video DTS");
    let (m2_audio_pts, _) = ts_pes_pts_dts(first_m2_audio).expect("m2 audio PTS");

    assert_eq!(m2_pcr_90khz, m1_max_ts + MIN_GAP_90KHZ, "m2 PCR rebased to exact frontier + 40 ms");
    assert_eq!(m2_video_decode, m1_max_ts + MIN_GAP_90KHZ, "m2 video DTS rebased to exact frontier + 40 ms");
    assert_eq!(m2_audio_pts, m1_max_ts + MIN_GAP_90KHZ + 4_500, "m2 audio PTS preserves +50 ms offset");
    assert_eq!(m2_video_presentation, m1_max_ts + MIN_GAP_90KHZ + 9_000, "m2 video PTS preserves +100 ms offset");
}

#[tokio::test]
async fn manual_switch_splices_ts_with_continuous_cc_markers_and_rebased_clocks() {
    use futures::StreamExt;

    let env = GroupPlaybackEnv::builder(&["solis", "korath"])
        .with_qos("solis", 1, 95)
        .origin_mode("solis", FakeOriginMode::TsStream(build_member_ts_with_clocks(SOLIS_PID, 100, 0, 0, 0)))
        .origin_mode("korath", FakeOriginMode::TsStream(build_member_ts_with_clocks(KORATH_PID, 5, 3, 5, 9)))
        .build()
        .await;
    disable_burst(&env);

    let mut events = env.app_state.event_manager.get_event_channel();
    let response = env.get_xtream_live(env.group_vid).await;
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let mut body = response.into_body().into_data_stream();
    let mut collected = Vec::new();

    tokio::time::timeout(Duration::from_secs(5), async {
        while !(has_pid(&collected, SOLIS_PID) && has_pid(&collected, AUDIO_PID)) {
            let chunk = body.next().await.expect("member 1 stream").expect("chunk");
            collected.extend_from_slice(&chunk);
        }
    })
    .await
    .expect("initial member 1 data");

    let streams = env.app_state.active_users.active_streams().await;
    let stream = streams.first().expect("active stream");
    let registry = Arc::clone(&env.app_state.failover_switch_registry);
    let stream_uid = stream.uid;
    let is_shared = stream.channel.shared;
    let target_id = stream.channel.target_id;
    let group_vid = stream.channel.group_virtual_id.unwrap_or(stream.channel.virtual_id);
    let korath_vid = env.member_vid("korath");
    let switch_task =
        tokio::spawn(
            async move { registry.switch_stream(stream_uid, is_shared, target_id, group_vid, korath_vid).await },
        );

    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(chunk)) = body.next().await {
            collected.extend_from_slice(&chunk);
            let pkts: Vec<&[u8]> = collected.as_chunks::<188>().0.iter().map(<[u8; 188]>::as_slice).collect();
            if let Some(k_pos) = pkts.iter().position(|p| ts_pid(p) == KORATH_PID) {
                if pkts[k_pos + 1..].iter().any(|p| ts_pid(p) == AUDIO_PID && ts_afc(p) == 0b01) {
                    break;
                }
            }
        }
    })
    .await
    .expect("member 2 spliced data");

    switch_task.await.expect("switch join").expect("manual switch ok");

    let switched_event = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(EventMessage::FailoverGroupMemberSwitched { from_member_vid, to_member_vid, reason, .. }) =
                events.recv().await
            {
                return (from_member_vid, to_member_vid, reason);
            }
        }
    })
    .await
    .expect("manual switch event");
    assert_eq!(switched_event, (env.member_vid("solis"), env.member_vid("korath"), SwitchReason::Manual));
    assert_spliced_ts_output(&collected);
}
