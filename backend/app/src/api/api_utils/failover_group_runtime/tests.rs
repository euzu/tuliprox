use super::failure_class_for;
use shared::model::SwitchReason;
use tuliprox_session::failover_group::FailureClass;

#[test]
fn upstream_error_class_follows_http_status() {
    assert_eq!(failure_class_for(SwitchReason::UpstreamError, Some(401)), FailureClass::Auth);
    assert_eq!(failure_class_for(SwitchReason::UpstreamError, Some(429)), FailureClass::Capacity);
    assert_eq!(failure_class_for(SwitchReason::UpstreamError, Some(502)), FailureClass::Stream);
    assert_eq!(failure_class_for(SwitchReason::UpstreamError, None), FailureClass::Transport);
    for reason in [SwitchReason::UpstreamEof, SwitchReason::Stall, SwitchReason::Underrun] {
        assert_eq!(failure_class_for(reason, Some(401)), FailureClass::Stream);
    }
}

mod switcher {
    use super::super::{
        clock_now, switch_member, GroupEnd, GroupFailoverContext, GroupFailoverDriver, GroupPoll, GroupSwitcher,
        ManualSwitchCommand, MemberHost, RuntimeMember, SwitchError, SwitchRequest,
    };
    use crate::api::{
        api_utils::tests::group_playback_support::{
            disable_burst, first_keyframe_pcr, member_pcr_gop, member_ts, FakeOriginMode, GroupPlaybackEnv,
        },
        model::{BoxedProviderStream, PlayerItem, PlayerSession, PlayerTitle, StreamError},
    };
    use bytes::Bytes;
    use futures::StreamExt;
    use shared::model::{FailoverGroupRuntimeConfig, PlaylistItemType, SwitchReason};
    use std::{
        sync::Arc,
        task::{Context, Poll},
        time::Duration,
    };

    struct FakeHost {
        body: Option<BoxedProviderStream>,
        preempted: bool,
        released: u32,
        installed: u32,
    }

    impl FakeHost {
        fn new(body: BoxedProviderStream, preempted: bool) -> Self {
            Self { body: Some(body), preempted, released: 0, installed: 0 }
        }
    }

    impl MemberHost for FakeHost {
        fn member_body(&mut self) -> Option<&mut BoxedProviderStream> { self.body.as_mut() }

        fn member_preempted(&self) -> bool { self.preempted }

        fn release_member(&mut self) {
            self.released += 1;
            self.body = None;
        }

        fn install_member(&mut self, member: RuntimeMember) {
            self.installed += 1;
            self.body = Some(member.stream);
        }
    }

    /// A driver for the first member with the global `shared_burst_secs`.
    fn driver_from_config(ctx: GroupFailoverContext) -> GroupFailoverDriver {
        let burst_secs = ctx.app_state.app_config.config.load().shared_burst_secs();
        GroupFailoverDriver::new(Arc::new(ctx), 0, burst_secs)
    }

    async fn switcher(failover: FailoverGroupRuntimeConfig) -> (GroupPlaybackEnv, GroupSwitcher) {
        switcher_in(GroupPlaybackEnv::builder(&["solis", "korath"]).build().await, failover)
    }

    fn switcher_in(env: GroupPlaybackEnv, failover: FailoverGroupRuntimeConfig) -> (GroupPlaybackEnv, GroupSwitcher) {
        disable_burst(&env);
        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover,
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "switcher-session".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let switcher = GroupSwitcher::new(driver_from_config(ctx));
        (env, switcher)
    }

    fn no_budget() -> FailoverGroupRuntimeConfig {
        FailoverGroupRuntimeConfig { max_outage_secs: 0, ..FailoverGroupRuntimeConfig::default() }
    }

    async fn poll(switcher: &mut GroupSwitcher, host: &mut impl MemberHost) -> GroupPoll {
        std::future::poll_fn(|cx: &mut Context<'_>| match switcher.poll_member(host, cx) {
            GroupPoll::Pending => Poll::Pending,
            ready => Poll::Ready(ready),
        })
        .await
    }

    fn poll_once(switcher: &mut GroupSwitcher, host: &mut impl MemberHost) -> GroupPoll {
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        switcher.poll_member(host, &mut cx)
    }

    #[tokio::test]
    async fn preempted_member_ends_without_switch() {
        let (_env, mut switcher) = switcher(FailoverGroupRuntimeConfig::default()).await;
        let mut host = FakeHost::new(futures::stream::empty().boxed(), true);
        assert!(matches!(poll(&mut switcher, &mut host).await, GroupPoll::Ended(GroupEnd::Eof)));
        assert_eq!((host.released, host.installed), (0, 0));
        assert!(!switcher.is_switching());
    }

    #[tokio::test]
    async fn spent_budget_ends_with_the_body_end() {
        let (_env, mut switcher) = switcher(no_budget()).await;
        let error = futures::stream::iter([Err(StreamError::Stream("provider reset".to_string()))]).boxed();
        let mut host = FakeHost::new(error, false);
        assert!(matches!(poll(&mut switcher, &mut host).await, GroupPoll::Ended(GroupEnd::Error(_))));
        assert_eq!(host.released, 0, "nothing is released when no switch follows");
    }

    #[tokio::test]
    async fn split_chunks_reach_the_client_in_order_before_the_end() {
        let (_env, mut switcher) = switcher(no_budget()).await;
        let ts = member_ts(0x100, 10);
        let chunks = vec![Ok(Bytes::copy_from_slice(&ts[..300])), Ok(Bytes::copy_from_slice(&ts[300..]))];
        let mut host = FakeHost::new(futures::stream::iter(chunks).boxed(), false);
        let mut sent = Vec::new();
        loop {
            match poll(&mut switcher, &mut host).await {
                GroupPoll::Data(bytes) => sent.extend_from_slice(&bytes),
                GroupPoll::Ended(GroupEnd::Eof) => break,
                _ => panic!("unexpected poll result"),
            }
        }
        assert_eq!(sent, ts[..ts.len() / 188 * 188]);
    }

    #[tokio::test]
    async fn stall_without_budget_ends_stalled() {
        let selection = FailoverGroupRuntimeConfig { no_data_timeout_secs: 1, ..no_budget() };
        let (_env, mut switcher) = switcher(selection).await;
        let mut host = FakeHost::new(futures::stream::pending().boxed(), false);
        let ended =
            tokio::time::timeout(Duration::from_secs(3), poll(&mut switcher, &mut host)).await.expect("bounded");
        assert!(matches!(ended, GroupPoll::Ended(GroupEnd::Stalled)));
    }

    /// A packet on PID 0x100 whose adaptation field carries `pcr_27mhz`.
    fn pcr_packet(pcr_27mhz: u64) -> Vec<u8> {
        let base = pcr_27mhz / 300;
        let ext = pcr_27mhz % 300;
        let byte = |value: u64| u8::try_from(value & 0xFF).expect("byte");
        let mut packet = vec![0x47, 0x01, 0x00, 0x20, 183, 0x10];
        packet.extend([
            byte(base >> 25),
            byte(base >> 17),
            byte(base >> 9),
            byte(base >> 1),
            byte((base & 1) << 7) | 0x7E | byte(ext >> 8),
            byte(ext),
        ]);
        packet.resize(188, 0xFF);
        packet
    }

    #[tokio::test]
    async fn slow_member_triggers_underrun_switch() {
        let selection = FailoverGroupRuntimeConfig {
            slow_source_pct: 90,
            slow_source_secs: 2,
            no_data_timeout_secs: 0,
            ..FailoverGroupRuntimeConfig::default()
        };
        let (_env, mut switcher) = switcher(selection).await;
        // Every 100 ms of wall time the provider delivers 40 ms of media.
        let slow = futures::stream::unfold(27_000_000_u64, |pcr| async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let next = pcr + 27_000 * 40;
            Some((Ok::<Bytes, StreamError>(Bytes::from(pcr_packet(next))), next))
        })
        .boxed();
        let mut host = FakeHost::new(slow, false);
        let underrun_switch = tokio::time::timeout(Duration::from_secs(8), async {
            while host.released == 0 {
                let _ = poll(&mut switcher, &mut host).await;
            }
        })
        .await;
        assert!(underrun_switch.is_ok(), "the underrun starts a switch");
    }

    /// Starts a switch away from the slow first member and waits until a member plays again.
    async fn switch_from_slow_member(switcher: &mut GroupSwitcher) {
        let mut host = FakeHost::new(futures::stream::pending().boxed(), false);
        assert!(switcher.start_switch(&mut host, SwitchReason::Underrun, None));
        let installed = tokio::time::timeout(Duration::from_secs(10), async {
            while host.installed == 0 {
                let polled = poll(switcher, &mut host).await;
                assert!(!matches!(polled, GroupPoll::Ended(_)), "playback ended: {polled:?}");
            }
        })
        .await;
        assert!(installed.is_ok(), "a member plays on");
    }

    async fn slow_member_env(korath: FakeOriginMode) -> GroupPlaybackEnv {
        GroupPlaybackEnv::builder(&["solis", "korath"])
            .max_connections("korath", 1)
            .origin_mode("solis", FakeOriginMode::TsStream(member_ts(0x100, 40)))
            .origin_mode("korath", korath)
            .build()
            .await
    }

    #[tokio::test]
    async fn slow_member_is_taken_again_when_no_other_member_opens() {
        let env = slow_member_env(FakeOriginMode::Status(503)).await;
        let (env, mut switcher) = switcher_in(env, FailoverGroupRuntimeConfig::default());
        switch_from_slow_member(&mut switcher).await;
        assert_eq!(switcher.driver.current, 0);
        assert!(env.origin_hits("korath") > 0, "the other member was tried first");
    }

    #[tokio::test]
    async fn slow_member_is_taken_again_when_the_other_provider_is_full() {
        let env = slow_member_env(FakeOriginMode::TsStream(member_ts(0x200, 40))).await;
        let held = env.hold("korath", -100);
        assert!(!held.is_empty());
        let (env, mut switcher) = switcher_in(env, FailoverGroupRuntimeConfig::default());
        switch_from_slow_member(&mut switcher).await;
        assert_eq!((switcher.driver.current, env.origin_hits("korath")), (0, 0));
    }

    #[tokio::test]
    async fn slow_member_returns_within_a_short_outage_budget() {
        let env = slow_member_env(FakeOriginMode::TsStream(member_ts(0x200, 40))).await;
        let _held = env.hold("korath", -100);
        let failover = FailoverGroupRuntimeConfig { max_outage_secs: 2, ..FailoverGroupRuntimeConfig::default() };
        let (_env, mut switcher) = switcher_in(env, failover);
        switch_from_slow_member(&mut switcher).await;
        assert_eq!(switcher.driver.current, 0);
    }

    #[tokio::test]
    async fn slow_member_returns_although_its_own_circuit_is_open() {
        let env = slow_member_env(FakeOriginMode::TsStream(member_ts(0x200, 40))).await;
        let _held = env.hold("korath", -100);
        env.open_circuit("solis");
        let (_env, mut switcher) = switcher_in(env, FailoverGroupRuntimeConfig::default());
        switch_from_slow_member(&mut switcher).await;
        assert_eq!(switcher.driver.current, 0);
    }

    #[tokio::test]
    async fn slot_that_frees_soon_goes_to_the_other_member_not_the_slow_one() {
        let env = slow_member_env(FakeOriginMode::TsStream(member_ts(0x200, 40))).await;
        let held = env.hold("korath", -100);
        let (env, mut switcher) = switcher_in(env, FailoverGroupRuntimeConfig::default());
        let app_state = Arc::clone(&env.app_state);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            for handle in held {
                app_state.connection_manager.release_provider_handle(Some(handle));
            }
        });
        switch_from_slow_member(&mut switcher).await;
        assert_eq!(switcher.driver.current, 1);
    }

    #[tokio::test]
    async fn slow_member_is_taken_again_when_the_other_provider_is_in_maintenance() {
        let env = slow_member_env(FakeOriginMode::TsStream(member_ts(0x200, 40))).await;
        env.app_state.maintenance.add("korath", None, 1).await.expect("maintenance");
        let (env, mut switcher) = switcher_in(env, FailoverGroupRuntimeConfig::default());
        switch_from_slow_member(&mut switcher).await;
        assert_eq!((switcher.driver.current, env.origin_hits("korath")), (0, 0));
    }

    #[tokio::test]
    async fn new_round_tries_an_excluded_member_before_the_slow_one() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath", "maris"])
            .origin_mode("solis", FakeOriginMode::TsStream(member_ts(0x100, 40)))
            .origin_mode("korath", FakeOriginMode::TsStream(member_ts(0x200, 40)))
            .origin_mode("maris", FakeOriginMode::Status(503))
            .build()
            .await;
        let (env, switcher) = switcher_in(env, FailoverGroupRuntimeConfig::default());
        let request = SwitchRequest {
            shared_allocation: None,
            stream_uid: None,
            previous: 0,
            exclude: vec![0, 1],
            prefer: None,
            deadline: tokio::time::Instant::now() + Duration::from_secs(10),
            reason: SwitchReason::Underrun,
        };
        let member = switch_member(Arc::clone(&switcher.driver.ctx), request).await;
        assert_eq!(member.map(|member| member.index), Some(1));
        assert_eq!((env.origin_hits("solis"), env.origin_hits("maris")), (0, 1));
    }

    #[tokio::test]
    async fn slow_member_that_fails_to_reopen_waits_for_a_new_round() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath"])
            .origin_mode("solis", FakeOriginMode::Status(503))
            .origin_mode("korath", FakeOriginMode::Status(503))
            .build()
            .await;
        let (env, switcher) = switcher_in(env, FailoverGroupRuntimeConfig::default());
        let request = SwitchRequest {
            shared_allocation: None,
            stream_uid: None,
            previous: 0,
            exclude: vec![0],
            prefer: None,
            deadline: tokio::time::Instant::now() + Duration::from_secs(3),
            reason: SwitchReason::Underrun,
        };
        assert!(switch_member(Arc::clone(&switcher.driver.ctx), request).await.is_none());
        // Rounds start after 0.5 s, 1 s and 2 s: every return of the slow member follows its own round.
        let (solis, korath) = (env.origin_hits("solis"), env.origin_hits("korath"));
        assert!((1..=3).contains(&solis), "slow member reopened {solis} times");
        assert!(korath > solis, "other member tried {korath} times");
    }

    #[tokio::test]
    async fn failed_slow_reopen_while_others_are_full_starts_a_new_round() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath", "maris"])
            .max_connections("maris", 1)
            .origin_mode("solis", FakeOriginMode::Status(503))
            .origin_mode("korath", FakeOriginMode::Status(503))
            .origin_mode("maris", FakeOriginMode::TsStream(member_ts(0x300, 40)))
            .build()
            .await;
        let _held = env.hold("maris", -100);
        let (env, switcher) = switcher_in(env, FailoverGroupRuntimeConfig::default());
        let request = SwitchRequest {
            shared_allocation: None,
            stream_uid: None,
            previous: 0,
            exclude: vec![0],
            prefer: None,
            deadline: tokio::time::Instant::now() + Duration::from_secs(3),
            reason: SwitchReason::Underrun,
        };
        assert!(switch_member(Arc::clone(&switcher.driver.ctx), request).await.is_none());
        // The other member is tried again before each further reopen of the slow member.
        let (solis, korath) = (env.origin_hits("solis"), env.origin_hits("korath"));
        assert!(korath >= 2 && korath >= solis, "slow member {solis} times, other member {korath} times");
        assert_eq!(env.origin_hits("maris"), 0);
    }

    #[tokio::test]
    async fn slow_member_a_session_is_fixed_to_is_opened_again() {
        let (env, mut switcher) = fixed_switcher().await;
        switch_from_slow_member(&mut switcher).await;
        assert_eq!((switcher.driver.current, env.origin_hits("korath")), (0, 0));
    }

    #[tokio::test]
    async fn bytes_that_never_reach_the_client_do_not_hold_off_the_stall() {
        let selection = FailoverGroupRuntimeConfig { no_data_timeout_secs: 1, ..no_budget() };
        let (_env, mut switcher) = switcher(selection).await;
        // Text instead of MPEG-TS every 100 ms: the aligner drops it all.
        let garbage = futures::stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Some((Ok::<Bytes, StreamError>(Bytes::from_static(b"<html>offline</html>")), ()))
        })
        .boxed();
        let mut host = FakeHost::new(garbage, false);
        let ended = tokio::time::timeout(Duration::from_secs(4), poll(&mut switcher, &mut host)).await;
        assert!(matches!(ended, Ok(GroupPoll::Ended(GroupEnd::Stalled))), "no media within the stall timeout");
    }

    #[tokio::test]
    async fn manual_switch_switches_to_target_member() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath"])
            .origin_mode("korath", FakeOriginMode::TsThenStall(member_ts(0x100, 20)))
            .build()
            .await;
        disable_burst(&env);
        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover: FailoverGroupRuntimeConfig::default(),
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "switcher-session".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let mut switcher = GroupSwitcher::new(driver_from_config(ctx));
        let mut host = FakeHost::new(futures::stream::pending().boxed(), false);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let target_vid = env.member_vid("korath");
        let sender = switcher.switch_sender();
        sender.send(ManualSwitchCommand { target_member_vid: target_vid, respondent: tx }).expect("send");

        let switch_result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match poll(&mut switcher, &mut host).await {
                    GroupPoll::Data(_) | GroupPoll::Keepalive(_) => {
                        if host.installed > 0 {
                            break;
                        }
                    }
                    GroupPoll::Ended(end) => panic!("ended unexpectedly: {end:?}"),
                    GroupPoll::Pending => {}
                }
            }
        })
        .await;
        assert!(switch_result.is_ok(), "switched to target member within timeout");
        assert_eq!(switcher.driver.current, 1);
        let res = rx.await.expect("response");
        assert!(res.is_ok(), "manual switch succeeded: {res:?}");
    }

    #[tokio::test]
    async fn manual_switch_failure_keeps_current_member() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath"])
            .origin_mode("korath", FakeOriginMode::Status(500))
            .build()
            .await;
        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover: FailoverGroupRuntimeConfig::default(),
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "switcher-session".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let mut switcher = GroupSwitcher::new(driver_from_config(ctx));
        let mut host = FakeHost::new(futures::stream::pending().boxed(), false);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let target_vid = env.member_vid("korath");
        let sender = switcher.switch_sender();
        sender.send(ManualSwitchCommand { target_member_vid: target_vid, respondent: tx }).expect("send");

        let returned = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match poll(&mut switcher, &mut host).await {
                    GroupPoll::Data(_) | GroupPoll::Keepalive(_) => {
                        if host.installed > 0 {
                            break;
                        }
                    }
                    GroupPoll::Ended(end) => panic!("stream ended on manual switch failure: {end:?}"),
                    GroupPoll::Pending => {}
                }
            }
        })
        .await;
        assert!(returned.is_ok(), "re-installed current member within timeout");
        assert_eq!(switcher.driver.current, 0, "stayed on current member (solis)");
        let res = rx.await.expect("response");
        assert!(res.is_err(), "manual switch reported failure: {res:?}");
    }

    #[tokio::test]
    async fn manual_switch_failure_does_not_adopt_third_member() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath", "maris"])
            .origin_mode("solis", FakeOriginMode::Status(500))
            .origin_mode("korath", FakeOriginMode::Status(500))
            .origin_mode("maris", FakeOriginMode::TsThenStall(member_ts(0x100, 20)))
            .build()
            .await;
        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover: FailoverGroupRuntimeConfig::default(),
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "switcher-session".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let mut switcher = GroupSwitcher::new(driver_from_config(ctx));
        let mut host = FakeHost::new(futures::stream::pending().boxed(), false);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let target_vid = env.member_vid("korath");
        let sender = switcher.switch_sender();
        sender.send(ManualSwitchCommand { target_member_vid: target_vid, respondent: tx }).expect("send");

        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match poll(&mut switcher, &mut host).await {
                    GroupPoll::Data(_) | GroupPoll::Keepalive(_) => {
                        assert_eq!(host.installed, 0, "unexpectedly installed a member");
                    }
                    GroupPoll::Ended(end) => return end,
                    GroupPoll::Pending => {}
                }
            }
        })
        .await;
        assert!(ended.is_ok(), "switch ended within timeout");
        assert!(matches!(ended.unwrap(), GroupEnd::SwitchFailed { reason: SwitchReason::Manual }));
        assert_eq!(switcher.driver.current, 0, "did not adopt third member (maris)");
        let res = rx.await.expect("response");
        assert_eq!(res.unwrap_err(), SwitchError::TargetFailedUnrestored);
    }

    #[tokio::test(start_paused = true)]
    async fn manual_switch_cooldown_rejects_subsequent_request_within_2s() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath", "maris"])
            .origin_mode("solis", FakeOriginMode::TsThenStall(member_ts(0x100, 50)))
            .origin_mode("korath", FakeOriginMode::TsThenStall(member_ts(0x100, 50)))
            .origin_mode("maris", FakeOriginMode::TsThenStall(member_ts(0x100, 50)))
            .build()
            .await;
        disable_burst(&env);
        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover: FailoverGroupRuntimeConfig::default(),
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "switcher-session".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let mut switcher = GroupSwitcher::new(driver_from_config(ctx));
        let mut host = FakeHost::new(futures::stream::pending().boxed(), false);

        let (tx1, rx1) = tokio::sync::oneshot::channel();
        let target_vid_korath = env.member_vid("korath");
        let sender = switcher.switch_sender();
        sender.send(ManualSwitchCommand { target_member_vid: target_vid_korath, respondent: tx1 }).expect("send 1");

        loop {
            match poll(&mut switcher, &mut host).await {
                GroupPoll::Data(_) | GroupPoll::Keepalive(_) => {
                    if host.installed > 0 {
                        break;
                    }
                }
                GroupPoll::Ended(end) => panic!("ended unexpectedly: {end:?}"),
                GroupPoll::Pending => {}
            }
        }
        let res1 = rx1.await.expect("res1");
        assert!(res1.is_ok(), "first switch accepted");
        assert_eq!(switcher.driver.current, 1);

        tokio::time::advance(Duration::from_secs(1)).await;

        let (tx2, rx2) = tokio::sync::oneshot::channel();
        let target_vid_maris = env.member_vid("maris");
        sender.send(ManualSwitchCommand { target_member_vid: target_vid_maris, respondent: tx2 }).expect("send 2");

        let _ = poll(&mut switcher, &mut host).await;
        let res2 = rx2.await.expect("res2");
        match res2 {
            Err(SwitchError::Cooldown { retry_after }) => {
                assert_eq!(retry_after, Duration::from_secs(1));
            }
            other => panic!("expected Cooldown, got {other:?}"),
        }

        tokio::time::advance(Duration::from_millis(1100)).await;

        let (tx3, rx3) = tokio::sync::oneshot::channel();
        sender.send(ManualSwitchCommand { target_member_vid: target_vid_maris, respondent: tx3 }).expect("send 3");

        loop {
            match poll(&mut switcher, &mut host).await {
                GroupPoll::Data(_) | GroupPoll::Keepalive(_) => {
                    if host.installed > 1 {
                        break;
                    }
                }
                GroupPoll::Ended(end) => panic!("ended unexpectedly: {end:?}"),
                GroupPoll::Pending => {}
            }
        }
        let res3 = rx3.await.expect("res3");
        assert!(res3.is_ok(), "third switch accepted after cooldown expired");
        assert_eq!(switcher.driver.current, 2);
    }

    #[tokio::test]
    async fn shared_stream_guard_cleanup_on_stream_drop() {
        use super::super::GroupFailoverStream;
        use futures::StreamExt;

        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target_name: env.target.name.as_str().into(),
            target: Arc::clone(&env.target),
            group: Arc::clone(&env.group_record),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            user: (*user).clone(),
            playback: shared::model::FailoverGroupPlayback {
                failover: FailoverGroupRuntimeConfig::default(),
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            req_headers: axum::http::HeaderMap::new(),
            session_token: "tok".into(),
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            share_stream: true,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: Some("group:1:100".into()),
            recording_slot: None,
        };
        let target_id = ctx.target.id;
        let group_vid = ctx.group.group_vid.get();
        let driver = driver_from_config(ctx);
        let stream = GroupFailoverStream::new(driver, futures::stream::empty().boxed(), None);

        // While stream exists, registry has the shared switch entry:
        assert!(env.app_state.failover_switch_registry.contains_shared(target_id, group_vid));

        // When stream ends / errors and drops:
        drop(stream);

        // Registry entry must be cleaned up:
        assert!(!env.app_state.failover_switch_registry.contains_shared(target_id, group_vid));
    }

    #[tokio::test]
    async fn driver_reads_trim_target_from_stream_config() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let make_ctx = || GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover: FailoverGroupRuntimeConfig::default(),
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "test-session".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let driver_default = driver_from_config(make_ctx());
        assert!(driver_default.is_aligning());

        disable_burst(&env);
        let driver_zero = driver_from_config(make_ctx());
        assert!(driver_zero.is_aligning(), "first member holds for the first RAP even with burst 0");
    }

    #[tokio::test(start_paused = true)]
    async fn first_member_budget_is_half_the_no_data_timeout() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover: FailoverGroupRuntimeConfig {
                    no_data_timeout_secs: 2,
                    ..FailoverGroupRuntimeConfig::default()
                },
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "test-first-budget".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let mut driver = driver_from_config(ctx);
        let started = clock_now();
        assert_eq!(driver.process_chunk(Bytes::from(pcr_packet(0))), None, "no-keyframe packet is held");
        assert_eq!(
            driver.aligner.hold_deadline(clock_now()),
            Some(started + Duration::from_secs(1)),
            "first member budget is half of the 2 s no-data timeout"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn first_member_flush_without_pat_emits_held_packets() {
        let (_env, mut switcher) = switcher(no_budget()).await;
        let packet = pcr_packet(0);
        assert_eq!(switcher.driver.process_chunk(Bytes::from(packet.clone())), None, "PAT-less packet is held");

        assert_eq!(switcher.driver.flush_held(), Some(Bytes::from(packet)), "flush emits the held packet");
        assert!(!switcher.driver.is_aligning());
    }

    #[tokio::test(start_paused = true)]
    async fn first_member_held_packets_emit_before_switched_member_is_polled() {
        let (_env, mut switcher) = switcher(no_budget()).await;
        let packet = pcr_packet(0);
        assert_eq!(
            switcher.driver.process_chunk(Bytes::from(packet.clone())),
            None,
            "packet is held before the first RAP"
        );

        let polls = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let counted = {
            let polls = Arc::clone(&polls);
            futures::stream::poll_fn(move |_cx| {
                polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                Poll::Pending
            })
            .boxed()
        };
        let member = RuntimeMember { index: 1, stream: counted, handle: None, cancel: None, allocation_id: None };
        switcher.switch = Some((Box::pin(async move { Some(member) }), SwitchReason::UpstreamEof));

        let mut host = FakeHost::new(futures::stream::pending().boxed(), false);
        match poll_once(&mut switcher, &mut host) {
            GroupPoll::Data(bytes) => assert_eq!(bytes.as_ref(), packet.as_slice(), "held packets go out first"),
            other => panic!("expected the held packet before the switched member, got {other:?}"),
        }
        assert_eq!(host.installed, 1, "the switch installed the replacement member");
        assert_eq!(switcher.driver.current, 1);
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 0, "replacement body not polled yet");

        assert!(matches!(poll_once(&mut switcher, &mut host), GroupPoll::Pending), "replacement is polled next");
        assert_eq!(polls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn first_member_held_packets_emit_when_the_switch_starts() {
        let (_env, mut switcher) = switcher(FailoverGroupRuntimeConfig::default()).await;
        let packet = pcr_packet(0);
        assert_eq!(
            switcher.driver.process_chunk(Bytes::from(packet.clone())),
            None,
            "packet is held before the first RAP"
        );

        let mut host = FakeHost::new(futures::stream::empty().boxed(), false);
        match poll_once(&mut switcher, &mut host) {
            GroupPoll::Data(bytes) => assert_eq!(bytes.as_ref(), packet.as_slice(), "held packets go out first"),
            other => panic!("expected the held packet when the switch starts, got {other:?}"),
        }
        assert_eq!(host.released, 1, "the failed member was released");
        assert_eq!(host.installed, 0, "the held packets do not wait for the replacement member");
        assert!(switcher.switch.is_some(), "the switch is still running");
    }

    #[tokio::test(start_paused = true)]
    async fn failed_switch_emits_first_member_held_packets_before_end() {
        let (_env, mut switcher) = switcher(no_budget()).await;
        let packet = pcr_packet(0);
        assert_eq!(
            switcher.driver.process_chunk(Bytes::from(packet.clone())),
            None,
            "packet is held before the first RAP"
        );
        switcher.switch = Some((Box::pin(async move { None }), SwitchReason::UpstreamEof));

        let mut host = FakeHost::new(futures::stream::pending().boxed(), false);
        match poll_once(&mut switcher, &mut host) {
            GroupPoll::Data(bytes) => {
                assert_eq!(bytes.as_ref(), packet.as_slice(), "held packets go out before the end");
            }
            other => panic!("expected the held packet before the end, got {other:?}"),
        }
        assert!(matches!(
            poll_once(&mut switcher, &mut host),
            GroupPoll::Ended(GroupEnd::SwitchFailed { reason: SwitchReason::UpstreamEof })
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn burst_zero_first_member_holds_until_first_rap() {
        let (_env, mut switcher) = switcher(no_budget()).await;
        assert!(switcher.driver.is_aligning(), "burst 0 still aligns the first member");
        assert_eq!(switcher.driver.process_chunk(Bytes::from(pcr_packet(0))), None, "pre-RAP packet is held");

        let gop = member_pcr_gop(0x100, 0, 2);
        let out = switcher.driver.process_chunk(Bytes::from(gop.clone()));
        assert_eq!(out, Some(Bytes::from(gop[188..].to_vec())), "emits from the first PAT");
        assert!(!switcher.driver.is_aligning());
    }

    struct SwitchBurstHost {
        body: Option<BoxedProviderStream>,
        replacement: Option<BoxedProviderStream>,
        installed: u32,
    }

    impl MemberHost for SwitchBurstHost {
        fn member_body(&mut self) -> Option<&mut BoxedProviderStream> { self.body.as_mut() }
        fn member_preempted(&self) -> bool { false }
        fn release_member(&mut self) { self.body = None; }
        fn install_member(&mut self, _member: RuntimeMember) {
            self.installed += 1;
            self.body = self.replacement.take();
        }
    }

    #[tokio::test]
    async fn switch_with_shared_burst_starts_at_expected_gop() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover: FailoverGroupRuntimeConfig::default(),
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "test-burst-switch".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let mut switcher = GroupSwitcher::new(GroupFailoverDriver::new(Arc::new(ctx), 0, 2));

        let gop0 = member_pcr_gop(0x200, 0, 2);
        let gop1 = member_pcr_gop(0x200, 1, 2);
        let gop2 = member_pcr_gop(0x200, 2, 2);
        let gop3 = member_pcr_gop(0x200, 3, 2);
        let gop4 = member_pcr_gop(0x200, 4, 2);

        let mut burst = Vec::new();
        burst.extend_from_slice(&gop0);
        burst.extend_from_slice(&gop1);
        burst.extend_from_slice(&gop2);
        burst.extend_from_slice(&gop3);

        let replacement = futures::stream::unfold(0_u32, move |step| {
            let burst = burst.clone();
            let gop4 = gop4.clone();
            async move {
                match step {
                    0 => Some((Ok(Bytes::from(burst)), 1)),
                    1 => {
                        tokio::time::sleep(Duration::from_millis(1100)).await;
                        Some((Ok(Bytes::from(gop4)), 2))
                    }
                    _ => None,
                }
            }
        })
        .boxed();

        let mut host = SwitchBurstHost {
            body: Some(futures::stream::empty().boxed()),
            replacement: Some(replacement),
            installed: 0,
        };

        let mut received = Vec::new();
        let loop_result = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match poll(&mut switcher, &mut host).await {
                    GroupPoll::Data(bytes) => {
                        received.extend_from_slice(&bytes);
                        break;
                    }
                    GroupPoll::Keepalive(_) | GroupPoll::Pending => {}
                    GroupPoll::Ended(end) => panic!("stream ended unexpectedly: {end:?}"),
                }
            }
        })
        .await;

        assert!(loop_result.is_ok(), "received settled output within timeout");
        assert_eq!(host.installed, 1, "member was installed on switch");

        // First keyframe packet of member 1 (PID 0x200) must start at GOP 2 (PCR 2s = 180,000 ticks)
        // because burst target was 2s and newest GOP was 4s (threshold = 4s - 2s = 2s).
        let first_pcr = first_keyframe_pcr(&received, 0x200);
        assert_eq!(first_pcr, Some(180_000), "switched stream trimmed GOP 0 and 1, starting at GOP 2");
    }

    #[tokio::test(start_paused = true)]
    async fn group_fresh_start_emits_at_first_rap_without_waiting() {
        let failover = FailoverGroupRuntimeConfig {
            no_data_timeout_secs: 4,
            max_outage_secs: 20,
            ..FailoverGroupRuntimeConfig::default()
        };
        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let mut config = (**env.app_state.app_config.config.load()).clone();
        if let Some(ref mut reverse_proxy) = config.reverse_proxy {
            if let Some(ref mut stream) = reverse_proxy.stream {
                stream.shared_burst_secs = 3;
            }
        }
        env.app_state.app_config.config.store(Arc::new(config));

        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover,
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "test-fresh-start".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let mut switcher = GroupSwitcher::new(driver_from_config(ctx));
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut host = FakeHost::new(rx.boxed(), false);

        // One GOP in the first chunk: its first RAP completes inside the chunk, so poll returns
        // the data from the PAT at once, with no time advance and no hold.
        let gop0 = member_pcr_gop(0x100, 0, 2);
        tx.unbounded_send(Ok(Bytes::from(gop0.clone()))).unwrap();
        let res = poll(&mut switcher, &mut host).await;
        match res {
            GroupPoll::Data(bytes) => assert_eq!(&bytes[..], &gop0[188..], "fresh start emits from the first PAT"),
            other => panic!("expected GroupPoll::Data at once, got {other:?}"),
        }
        assert_eq!(host.released, 0, "no switch occurred");
        assert_eq!(switcher.driver.current, 0, "still on member 0");
        assert!(!switcher.driver.is_aligning());
    }

    #[tokio::test(start_paused = true)]
    async fn group_fresh_start_on_bursty_member_emits_first_chunk_at_once() {
        let failover = FailoverGroupRuntimeConfig {
            no_data_timeout_secs: 4,
            max_outage_secs: 20,
            ..FailoverGroupRuntimeConfig::default()
        };
        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let mut config = (**env.app_state.app_config.config.load()).clone();
        if let Some(ref mut reverse_proxy) = config.reverse_proxy {
            if let Some(ref mut stream) = reverse_proxy.stream {
                stream.shared_burst_secs = 3;
            }
        }
        env.app_state.app_config.config.store(Arc::new(config));

        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover,
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "test-fresh-start".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let mut switcher = GroupSwitcher::new(driver_from_config(ctx));
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut host = FakeHost::new(rx.boxed(), false);

        // A startup burst of four GOPs in one chunk emits from the first PAT at once.
        let mut burst = Vec::new();
        for sec in 0..4_u64 {
            burst.extend_from_slice(&member_pcr_gop(0x100, sec, 2));
        }
        tx.unbounded_send(Ok(Bytes::from(burst.clone()))).unwrap();
        let res = poll(&mut switcher, &mut host).await;
        match res {
            GroupPoll::Data(bytes) => assert_eq!(&bytes[..], &burst[188..], "burst emits from the first PAT"),
            other => panic!("expected GroupPoll::Data at once, got {other:?}"),
        }
        assert_eq!(host.released, 0, "no switch occurred");
        assert_eq!(switcher.driver.current, 0, "still on member 0");
        assert!(!switcher.driver.is_aligning());
    }

    #[tokio::test(start_paused = true)]
    #[allow(clippy::too_many_lines)]
    async fn switch_hold_releases_at_player_buffer_floor_while_body_pending() {
        let failover = FailoverGroupRuntimeConfig {
            no_data_timeout_secs: 10,
            max_outage_secs: 20,
            ..FailoverGroupRuntimeConfig::default()
        };
        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let mut config = (**env.app_state.app_config.config.load()).clone();
        if let Some(ref mut reverse_proxy) = config.reverse_proxy {
            if let Some(ref mut stream) = reverse_proxy.stream {
                stream.shared_burst_secs = 3;
            }
        }
        env.app_state.app_config.config.store(Arc::new(config));

        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover,
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "test-switch-floor-hold".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let mut switcher = GroupSwitcher::new(driver_from_config(ctx));

        // Member 0 plays media seconds 0..=4 at once (PCR only, so no PSI versions are emitted): the player buffer
        // grows by the media delta (4 s) minus the wall time (0 s), all at the same paused instant. The first PCR
        // packet is held by the first-RAP alignment and dropped by finish_at (it has no PAT); sending it again
        // passes through and starts the emitted clock.
        let _ = switcher.driver.process_chunk(Bytes::from(pcr_packet(0)));
        let _ = switcher.driver.aligner.finish_at(clock_now());
        let _ = switcher.driver.process_chunk(Bytes::from(pcr_packet(0)));
        for sec in 1..=4_u64 {
            let _ = switcher.driver.process_chunk(Bytes::from(pcr_packet(sec * 27_000_000)));
        }
        let _ = switcher.driver.take_pending_output();

        // One wall second drains the buffer: 4 s - 1 s = 3 s at the switch.
        tokio::time::advance(Duration::from_secs(1)).await;
        let switch_instant = tokio::time::Instant::now();
        switcher.driver.on_switched(1);
        assert_eq!(switcher.driver.aligner.buffer_at(clock_now()), Duration::from_secs(3), "buffer at the switch");

        // Burst target 3 s, remaining buffer 3 s: the floor (remaining <= 1 s) is reached 2 s after the switch.
        // The hold deadline is min(SPLICE_BUDGET, no_data_timeout / 2) = 4 s, the stall timeout 10 s.
        let floor_instant = switch_instant + Duration::from_secs(2);
        let hold_deadline = switch_instant + Duration::from_secs(4);
        let stall_deadline = switch_instant + Duration::from_secs(10);

        // Member 1: a burst of 2 s media with one RAP (PCR 0) at once, then realtime chunks every 100 ms.
        // Until the floor, the effective target equals the elapsed time, so the only RAP (span 2 s + elapsed)
        // is older than effective target + FRESH_RAP_SLACK: the settled hold stays held.
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut host = FakeHost::new(rx.boxed(), false);
        let gop0 = member_pcr_gop(0x100, 0, 2);
        let mut burst = gop0.clone();
        for pcr_ms in [500_u64, 1000, 1500, 2000] {
            burst.extend(pcr_packet(pcr_ms * 27_000));
        }
        tx.unbounded_send(Ok(Bytes::from(burst))).unwrap();
        let res = poll_once(&mut switcher, &mut host);
        assert!(matches!(res, GroupPoll::Pending), "holding the burst got: {res:?}");
        // Without more data the RAP (span 2 s) would turn fresh once the effective target reaches 1.5 s.
        assert_eq!(
            switcher.driver.aligner.hold_deadline(clock_now()),
            Some((switch_instant + Duration::from_millis(1500)).into_std()),
            "the next wake is the fresh-RAP instant, not the hold deadline"
        );

        for step in 1..=19_u64 {
            tokio::time::advance(Duration::from_millis(100)).await;
            tx.unbounded_send(Ok(Bytes::from(pcr_packet((2000 + step * 100) * 27_000)))).unwrap();
            let res = poll_once(&mut switcher, &mut host);
            assert!(
                matches!(res, GroupPoll::Pending),
                "settled hold with a stale RAP stays held at step {step}: {res:?}"
            );
        }
        assert_eq!(tokio::time::Instant::now(), switch_instant + Duration::from_millis(1900));

        // The provider body now stays pending: the hold must wake by itself at the floor instant.
        let handle = tokio::spawn(async move {
            let res = poll(&mut switcher, &mut host).await;
            (switcher, host, res)
        });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_millis(100)).await;
        let (switcher, host, res) = handle.await.expect("poll task");
        let emit_instant = tokio::time::Instant::now();

        assert_eq!(emit_instant, floor_instant, "released at the floor instant");
        assert!(emit_instant < hold_deadline, "earlier than the hold deadline");
        assert!(emit_instant < stall_deadline, "earlier than the stall timeout");
        let bytes = match res {
            GroupPoll::Data(bytes) => bytes,
            other => panic!("expected GroupPoll::Data at the floor instant, got {other:?}"),
        };
        assert_eq!(&bytes[..188], &gop0[188..376], "emitted bytes start at the PAT of the RAP");
        assert_eq!(bytes.len(), gop0.len() - 188 + (4 + 19) * 188, "the held bytes from the PAT on");
        assert_eq!(switcher.driver.pending_since, Some(emit_instant.into_std()), "pending_since is the flush instant");
        assert_eq!(host.released, 0, "no switch occurred");
        assert_eq!(switcher.driver.current, 1, "still on the switched-to member");
    }

    #[tokio::test]
    async fn test_f3_5_held_member_then_eof_emits_data_then_ended_eof() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let mut config = (**env.app_state.app_config.config.load()).clone();
        if let Some(ref mut reverse_proxy) = config.reverse_proxy {
            if let Some(ref mut stream) = reverse_proxy.stream {
                stream.shared_burst_secs = 3;
            }
        }
        env.app_state.app_config.config.store(Arc::new(config));

        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover: no_budget(),
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "test-f3-5-eof".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let mut switcher = GroupSwitcher::new(driver_from_config(ctx));

        let gop0 = member_pcr_gop(0x100, 0, 2);
        let stream = futures::stream::iter(vec![Ok(Bytes::from(gop0.clone()))]).boxed();
        let mut host = FakeHost::new(stream, false);

        // First poll: returns the exact held bytes as Data!
        let poll1 = poll(&mut switcher, &mut host).await;
        match poll1 {
            GroupPoll::Data(bytes) => assert_eq!(&bytes[..188], &gop0[188..376], "starts at PAT"),
            other => panic!("expected GroupPoll::Data on EOF with held bytes, got {other:?}"),
        }

        // Second poll: returns Ended(Eof)
        let poll2 = poll(&mut switcher, &mut host).await;
        assert!(matches!(poll2, GroupPoll::Ended(GroupEnd::Eof)));
    }

    #[tokio::test]
    async fn test_f3_5_held_member_then_error_emits_data_then_ended_error() {
        let env = GroupPlaybackEnv::builder(&["solis", "korath"]).build().await;
        let mut config = (**env.app_state.app_config.config.load()).clone();
        if let Some(ref mut reverse_proxy) = config.reverse_proxy {
            if let Some(ref mut stream) = reverse_proxy.stream {
                stream.shared_burst_secs = 3;
            }
        }
        env.app_state.app_config.config.store(Arc::new(config));

        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover: no_budget(),
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            ),
            req_headers: axum::http::HeaderMap::new(),
            session_token: "test-f3-5-err".into(),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        let mut switcher = GroupSwitcher::new(driver_from_config(ctx));

        let gop0 = member_pcr_gop(0x100, 0, 2);
        let stream = futures::stream::iter(vec![
            Ok(Bytes::from(gop0.clone())),
            Err(StreamError::Stream("upstream boom".into())),
        ])
        .boxed();
        let mut host = FakeHost::new(stream, false);

        // First poll: returns the exact held bytes as Data!
        let poll1 = poll(&mut switcher, &mut host).await;
        match poll1 {
            GroupPoll::Data(bytes) => assert_eq!(&bytes[..188], &gop0[188..376], "starts at PAT"),
            other => panic!("expected GroupPoll::Data on error with held bytes, got {other:?}"),
        }

        // Second poll: returns Ended(Error)
        let poll2 = poll(&mut switcher, &mut host).await;
        assert!(matches!(poll2, GroupPoll::Ended(GroupEnd::Error(_))));
    }

    #[tokio::test]
    async fn test_f3_5_first_rap_without_pat_then_eof_ends_without_data() {
        let (_env, mut switcher) = switcher(no_budget()).await;
        // Member 0 has no burst (target 0), so begin_member on member 1 starts Aligning::FirstRap
        switcher.driver.on_switched(1);
        assert!(switcher.driver.is_aligning());

        // Member 1 body delivers non-PAT packets (e.g. video continuation without PAT), then EOF:
        let non_pat_pkt = vec![0x47, 0x01, 0x00, 0x10, 0xFF];
        let mut non_pat_chunk = non_pat_pkt;
        non_pat_chunk.resize(188, 0xFF);
        let stream = futures::stream::iter(vec![Ok(Bytes::from(non_pat_chunk))]).boxed();
        let mut host = FakeHost::new(stream, false);

        // Poll must end WITHOUT emitting data (no mid-GOP garbage prefix):
        let poll_res = poll(&mut switcher, &mut host).await;
        assert!(
            matches!(poll_res, GroupPoll::Ended(GroupEnd::Eof)),
            "FirstRap without PAT must end directly without emitting data, got {poll_res:?}"
        );
    }

    /// A switcher whose fingerprint and session token carry a web player session fixed to solis.
    async fn fixed_switcher() -> (GroupPlaybackEnv, GroupSwitcher) {
        let env = GroupPlaybackEnv::builder(&["solis", "korath"])
            .origin_mode("solis", FakeOriginMode::TsStream(member_ts(0x100, 40)))
            .origin_mode("korath", FakeOriginMode::TsStream(member_ts(0x200, 4)))
            .build()
            .await;
        disable_burst(&env);
        let solis_vid = env.member_vid("solis");
        let session_id = env
            .app_state
            .player_sessions
            .start(
                PlayerSession {
                    username: "viewer".to_string(),
                    admin: None,
                    claims: None,
                    target_id: env.target.id,
                    title: PlayerTitle::Playlist(PlayerItem {
                        virtual_id: solis_vid,
                        item_type: PlaylistItemType::Live,
                        extension: "ts".to_string(),
                        archive: None,
                    }),
                },
                None,
                4,
            )
            .expect("player session");
        let user = env.app_state.app_config.get_user_credentials("viewer").expect("viewer");
        let ctx = GroupFailoverContext {
            app_state: Arc::clone(&env.app_state),
            target: Arc::clone(&env.target),
            target_name: env.target.name.as_str().into(),
            group: Arc::clone(&env.group_record),
            playback: shared::model::FailoverGroupPlayback {
                failover: FailoverGroupRuntimeConfig::default(),
                ..shared::model::FailoverGroupsConfig::default().playback(None)
            },
            user: (*user).clone(),
            fingerprint: crate::auth::Fingerprint::new(
                "fp".to_string(),
                "127.0.0.1".to_string(),
                std::net::SocketAddr::from(([127, 0, 0, 1], 1)),
            )
            .with_tp_session_id(Some(Arc::from(session_id.as_str()))),
            req_headers: axum::http::HeaderMap::new(),
            session_token: Arc::from(format!("tp:{session_id}|viewer|{solis_vid}")),
            connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
            connection_permission: shared::model::UserConnectionPermission::Allowed,
            share_stream: false,
            base_channel: shared::model::StreamChannel::default(),
            shared_key: None,
            recording_slot: None,
        };
        (env, GroupSwitcher::new(driver_from_config(ctx)))
    }

    #[tokio::test]
    async fn fixed_member_does_not_switch_automatically_but_a_manual_switch_still_works() {
        let (env, mut switcher) = fixed_switcher().await;
        let mut host = FakeHost::new(futures::stream::empty().boxed(), false);
        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match poll(&mut switcher, &mut host).await {
                    GroupPoll::Data(_) | GroupPoll::Keepalive(_) => {
                        assert_eq!(host.installed, 0, "unexpectedly installed a member");
                    }
                    GroupPoll::Ended(end) => return end,
                    GroupPoll::Pending => {}
                }
            }
        })
        .await;
        assert!(matches!(ended, Ok(GroupEnd::SwitchFailed { reason: SwitchReason::UpstreamEof })));
        assert_eq!(switcher.driver.current, 0);
        assert_eq!(env.origin_hits("korath"), 0);

        let (env, mut switcher) = fixed_switcher().await;
        let mut host = FakeHost::new(futures::stream::pending().boxed(), false);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let sender = switcher.switch_sender();
        sender.send(ManualSwitchCommand { target_member_vid: env.member_vid("korath"), respondent: tx }).expect("send");
        let switch_done = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match poll(&mut switcher, &mut host).await {
                    GroupPoll::Data(_) | GroupPoll::Keepalive(_) => {
                        if host.installed > 0 {
                            break;
                        }
                    }
                    GroupPoll::Ended(end) => panic!("ended unexpectedly: {end:?}"),
                    GroupPoll::Pending => {}
                }
            }
        })
        .await;
        assert!(switch_done.is_ok(), "manual switch within timeout");
        assert_eq!(switcher.driver.current, 1);
        assert_eq!(rx.await.expect("response"), Ok(()));
        assert_eq!(env.origin_hits("korath"), 1);
    }

    #[tokio::test]
    async fn a_switch_of_the_shared_stream_moves_the_session_of_every_viewer() {
        use crate::api::api_utils::failover_group::{fix_switched_viewers, fixed_member_index_for};

        let (env, switcher) = fixed_switcher().await;
        let token = Arc::clone(&switcher.driver.ctx.session_token);
        let group_vid = env.group_record.group_vid.get();
        let fixed = || fixed_member_index_for(&env.app_state, &env.group_record, None, Some(&token));
        let channel = shared::model::StreamChannel {
            shared: true,
            item_type: PlaylistItemType::Live,
            target_id: env.target.id,
            virtual_id: group_vid,
            group_virtual_id: Some(group_vid),
            ..Default::default()
        };
        let addr = std::net::SocketAddr::from(([127, 0, 0, 1], 2));
        let fingerprint = crate::auth::Fingerprint::new("fp".to_string(), "127.0.0.1".to_string(), addr);
        env.app_state.active_users.add_connection(&addr).await;
        env.app_state
            .active_users
            .update_connection(tuliprox_session::ActiveUserConnectionParams {
                uid: 1,
                meter_uid: 0,
                username: "viewer",
                max_connections: 0,
                soft_connections: 0,
                connection_kind: tuliprox_session::active_provider_manager::ConnectionKind::Normal,
                priority: 0,
                soft_priority: 0,
                fingerprint: &fingerprint,
                provider: "solis".into(),
                stream_channel: &channel,
                user_agent: std::borrow::Cow::Borrowed("ua"),
                session_token: Some(&token),
                history: tuliprox_session::HistoryDecision::default(),
            })
            .await
            .expect("stream should register");
        assert_eq!(fixed(), Some(0));

        let korath = env.member_vid("korath");
        fix_switched_viewers(&env.app_state, env.target.id + 1, &env.group_record, korath).await;
        assert_eq!(fixed(), Some(0), "a group of another target");
        fix_switched_viewers(&env.app_state, env.target.id, &env.group_record, korath).await;
        assert_eq!(fixed(), Some(1));
    }

    fn split_audio_pes_packets(pid: u16, pts_90khz: u64) -> (Vec<u8>, Vec<u8>) {
        let byte = |shift: u32, mask: u64| u8::try_from((pts_90khz >> shift) & mask).expect("pts byte");
        let pts_bytes = [
            0x21 | (byte(30, 0x07) << 1),
            byte(22, 0xFF),
            (byte(15, 0x7F) << 1) | 0x01,
            byte(7, 0xFF),
            (byte(0, 0x7F) << 1) | 0x01,
        ];
        let mut header = vec![0x00, 0x00, 0x01, 0xC0, 0x00, 0x00, 0x80, 0x80, 0x05];
        header.extend_from_slice(&pts_bytes);
        let (head, tail) = header.split_at(11);
        let af_len = 184 - 1 - head.len();
        let pid_hi = u8::try_from((pid >> 8) & 0x1F).expect("pid high");
        let pid_lo = u8::try_from(pid & 0xFF).expect("pid low");
        let mut part1 = vec![0x47, 0x40 | pid_hi, pid_lo, 0x30, u8::try_from(af_len).expect("af_len"), 0x00];
        part1.extend(std::iter::repeat_n(0xFF, af_len - 1));
        part1.extend_from_slice(head);
        assert_eq!(part1.len(), 188);

        let mut part2 = vec![0x47, pid_hi, pid_lo, 0x10];
        part2.extend_from_slice(tail);
        part2.extend_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        part2.resize(188, 0xFF);
        (part1, part2)
    }

    fn ts_pid(packet: &[u8]) -> u16 { (u16::from(packet[1] & 0x1F) << 8) | u16::from(packet[2]) }

    #[tokio::test(start_paused = true)]
    async fn post_alignment_pes_hold_drains_before_member_switch_and_drops_unaligned_later_member() {
        let (_env, mut switcher) = switcher(no_budget()).await;
        let driver = &mut switcher.driver;
        assert!(driver.process_chunk(Bytes::from(member_pcr_gop(0x100, 0, 1))).is_some());
        driver.on_switched(1);
        assert!(driver.process_chunk(Bytes::from(member_pcr_gop(0x100, 0, 1))).is_some());
        assert!(!driver.is_aligning());

        let (audio_p1, _) = split_audio_pes_packets(0x101, 90_000);
        let trailing_video = pcr_packet(27_000);
        let mut chunk = audio_p1;
        chunk.extend_from_slice(&trailing_video);
        assert_eq!(driver.process_chunk(Bytes::from(chunk)), None);
        assert_eq!(driver.aligner.pes_hold_len(), 2 * 188);

        driver.on_switched(2);
        let flushed = driver.take_pending_output().expect("post-alignment pes_hold flushed before switch");
        assert_eq!(flushed.len(), 2 * 188);
        assert_eq!(ts_pid(&flushed[..188]), 0x101);
        assert_eq!(ts_pid(&flushed[188..]), 0x100);
        assert_eq!(driver.aligner.pes_hold_len(), 0);
        assert!(driver.take_pending_output().is_none());

        assert!(driver.is_aligning());
        assert_eq!(driver.process_chunk(Bytes::from(pcr_packet(54_000))), None);
        driver.on_switched(0);
        assert_eq!(driver.take_pending_output(), None, "unaligned later member without PAT is still dropped");
    }

    #[tokio::test(start_paused = true)]
    async fn post_alignment_pes_hold_prevents_false_stall_and_flushes_on_real_stall() {
        let selection = FailoverGroupRuntimeConfig { no_data_timeout_secs: 2, ..no_budget() };
        let (_env, mut switcher) = switcher(selection).await;
        let (tx, rx) = futures::channel::mpsc::unbounded();
        let mut host = FakeHost::new(rx.boxed(), false);

        assert!(switcher.driver.process_chunk(Bytes::from(member_pcr_gop(0x100, 0, 1))).is_some());
        switcher.driver.on_switched(1);
        tx.unbounded_send(Ok(Bytes::from(member_pcr_gop(0x100, 0, 1)))).expect("send member 1 gop");
        assert!(matches!(poll_once(&mut switcher, &mut host), GroupPoll::Data(_)));
        assert!(!switcher.driver.is_aligning());
        assert!(matches!(poll_once(&mut switcher, &mut host), GroupPoll::Pending));

        let (audio_p1, audio_p2) = split_audio_pes_packets(0x101, 90_000);
        tokio::time::advance(Duration::from_millis(1500)).await;
        tx.unbounded_send(Ok(Bytes::from(audio_p1.clone()))).expect("send split audio part 1");
        assert!(matches!(poll_once(&mut switcher, &mut host), GroupPoll::Pending));
        assert_eq!(switcher.driver.aligner.pes_hold_len(), 188);

        // Past the original 2 s deadline, only 1 s since split part 1 arrived.
        tokio::time::advance(Duration::from_millis(1000)).await;
        assert!(matches!(poll_once(&mut switcher, &mut host), GroupPoll::Pending));
        tx.unbounded_send(Ok(Bytes::from(audio_p2))).expect("send split audio part 2");
        let emitted = match poll_once(&mut switcher, &mut host) {
            GroupPoll::Data(bytes) => bytes,
            other => panic!("expected split audio packets without false stall, got {other:?}"),
        };
        assert_eq!(emitted.len(), 2 * 188);
        assert_eq!(ts_pid(&emitted[..188]), 0x101);
        assert_eq!(ts_pid(&emitted[188..]), 0x101);

        tx.unbounded_send(Ok(Bytes::from(audio_p1))).expect("send unclosed split audio part 1");
        assert!(matches!(poll_once(&mut switcher, &mut host), GroupPoll::Pending));
        tokio::time::advance(Duration::from_millis(2000)).await;
        let flushed = match poll_once(&mut switcher, &mut host) {
            GroupPoll::Data(bytes) => bytes,
            other => panic!("expected held packet flush on stall, got {other:?}"),
        };
        assert_eq!(flushed.len(), 188);
        assert_eq!(ts_pid(&flushed), 0x101);
        assert!(matches!(poll_once(&mut switcher, &mut host), GroupPoll::Ended(GroupEnd::Stalled)));
    }
}
