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
