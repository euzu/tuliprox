use super::{
    super::failover_group::{
        acquire_group_member, acquire_group_member_with_race, group_playback_settings, group_representative,
        member_key, member_open_channel, member_stream_channel, CircuitView, GroupSelectionFailure,
        GroupSelectionRequest,
    },
    support::{create_test_app_config, create_test_app_state_for_config},
};
use crate::api::model::AppState;
use arc_swap::ArcSwap;
use shared::{
    model::{
        AutoGroupOverrideDto, ChannelMemberRefDto, FailoverGroupPolicy, FailoverGroupsConfig, InputType,
        MemberSelectorDto, PlaylistItemType, ReverseProxyConfigDto, StreamChannel, StreamConfigDto,
        TargetFailoverOverridesDto, VirtualId, XtreamCluster,
    },
    utils::Internable,
};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tuliprox_core::model::{Config, ConfigInput, ProviderHandle, ReverseProxyConfig, SourcesConfig};
use tuliprox_repository::{
    failover_group_repository::{FailoverGroupRecord, GroupMember},
    FailoverGroupOrigin,
};
use tuliprox_session::{
    active_provider_manager::{CapacityTier, ConnectionKind},
    failover_group::{FailureClass, SelectionMode},
};

static CLIENT_ADDR: std::sync::LazyLock<SocketAddr> =
    std::sync::LazyLock::new(|| "127.0.0.1:40000".parse().expect("valid client addr"));

fn addr(port: u16) -> SocketAddr { SocketAddr::from(([127, 0, 0, 1], port)) }

fn xtream_input(id: u16, name: &str, max_connections: u16) -> Arc<ConfigInput> {
    Arc::new(ConfigInput {
        id,
        name: name.intern(),
        input_type: InputType::Xtream,
        url: format!("http://{name}.invalid"),
        username: Some("user".into()),
        password: Some("pass".into()),
        enabled: true,
        max_connections,
        ..ConfigInput::default()
    })
}

fn group_member(input: &str, stream_id: &str, provider_id: u32, member_vid: u32) -> GroupMember {
    GroupMember {
        member_vid: VirtualId::new(member_vid),
        input_name: input.into(),
        provider_id,
        input_stream_id: stream_id.into(),
        url: format!("http://{input}.invalid/{stream_id}.ts").into(),
        item_type: PlaylistItemType::Live,
        cluster: XtreamCluster::Live,
        title: format!("{input} stream").into(),
        archive: None,
        epg_channel_id: None,
        additional_properties: None,
        input_url: Arc::from(""),
        upstream_user_agent: None,
        group: None,
    }
}

fn app_config_with_sources(sources: SourcesConfig) -> tuliprox_core::model::AppConfig {
    app_config_with_sources_and_config(sources, Config::default())
}

fn app_config_with_sources_and_config(sources: SourcesConfig, mut config: Config) -> tuliprox_core::model::AppConfig {
    let dto = ReverseProxyConfigDto {
        stream: Some(StreamConfigDto { grace_period_millis: 2_000, ..StreamConfigDto::default() }),
        ..ReverseProxyConfigDto::default()
    };
    config.reverse_proxy = Some(ReverseProxyConfig::from(&dto));
    let mut app_config = create_test_app_config();
    app_config.config = Arc::new(ArcSwap::from_pointee(config));
    app_config.sources = Arc::new(ArcSwap::from_pointee(sources));
    app_config
}

struct SelectionEnv {
    app_state: Arc<AppState>,
    group: FailoverGroupRecord,
    config: FailoverGroupsConfig,
    target: Arc<str>,
}

impl SelectionEnv {
    fn new(members: &[(&str, u16)]) -> Self {
        let sources = SourcesConfig {
            inputs: members
                .iter()
                .enumerate()
                .map(|(i, (name, max))| xtream_input(u16::try_from(i + 1).expect("id"), name, *max))
                .collect(),
            ..SourcesConfig::default()
        };
        let app_state = create_test_app_state_for_config(Arc::new(app_config_with_sources(sources)));
        let group = FailoverGroupRecord {
            group_vid: VirtualId::new(1),
            key: "zdf".into(),
            origin: FailoverGroupOrigin::Auto,
            policy: FailoverGroupPolicy::Priority,
            orphaned: Vec::new(),
            members: members
                .iter()
                .enumerate()
                .map(|(i, (name, _))| {
                    group_member(
                        name,
                        &(i + 1).to_string(),
                        u32::try_from(i + 1).expect("provider_id"),
                        100 + u32::try_from(i).expect("member_vid"),
                    )
                })
                .collect(),
        };
        Self { app_state, group, config: FailoverGroupsConfig::default(), target: "Main".into() }
    }

    fn hold(&self, input: &str, priority: i8) -> ProviderHandle {
        self.app_state
            .active_provider
            .acquire_connection(&input.into(), &addr(200), priority, ConnectionKind::Normal)
            .expect("hold slot")
    }

    fn request<'a>(&'a self, exclude: &'a [usize], allow_grace: bool) -> GroupSelectionRequest<'a> {
        GroupSelectionRequest {
            allow_provider_grace: allow_grace,
            exclude,
            ..GroupSelectionRequest::new(
                &self.target,
                &self.group,
                self.config.start,
                &CLIENT_ADDR,
                "viewer",
                0,
                ConnectionKind::Normal,
            )
        }
    }

    fn slots_in_use(&self) -> usize {
        self.app_state.active_provider.active_connections().unwrap_or_default().values().sum()
    }

    fn install_auto_order(&self, order: Vec<MemberSelectorDto>) {
        let mut section = TargetFailoverOverridesDto::new(self.target.as_ref());
        section.auto_overrides =
            vec![AutoGroupOverrideDto { auto_key: "zdf".to_string(), order, ..AutoGroupOverrideDto::default() }];
        let entry = Arc::new(tuliprox_core::model::TargetOverridesEntry {
            overrides: section,
            file: std::path::PathBuf::from("failover.yml"),
            etag: Arc::from("etag-2"),
            findings: Vec::new(),
        });
        let mut overrides = tuliprox_core::model::FailoverOverrides::default();
        overrides.sections.insert(Arc::clone(&self.target), entry);
        self.app_state.app_config.failover.store(Arc::new(overrides));
    }
}

fn static_selector(input: &str, stream_id: &str) -> MemberSelectorDto {
    ChannelMemberRefDto { input: input.to_string(), stream_id: stream_id.to_string() }.into()
}

#[tokio::test]
async fn free_member_is_preferred_over_better_member_needing_grace() {
    let env = SelectionEnv::new(&[("korath", 1), ("solis", 1)]);
    let _blocker = env.hold("korath", 0);
    let acquired = acquire_group_member(&env.app_state, env.request(&[], true)).await.expect("acquired");
    assert_eq!((acquired.index, acquired.tier), (1, CapacityTier::Free));
}

#[tokio::test]
async fn lost_race_on_free_reprobes_free_before_grace() {
    let env = SelectionEnv::new(&[("solis", 1), ("korath", 1), ("veyra", 1)]);
    let _veyra_full = env.hold("veyra", 0);
    let acquired = acquire_group_member_with_race(&env.app_state, env.request(&[], true), |state| {
        let handle = state.active_provider.acquire_connection(&"solis".into(), &addr(201), 0, ConnectionKind::Normal);
        std::mem::forget(handle);
    })
    .await
    .expect("acquired");
    assert_eq!((acquired.index, acquired.tier), (1, CapacityTier::Free));
}

#[tokio::test]
async fn own_release_keeps_best_member_when_zapping() {
    let env = SelectionEnv::new(&[("korath", 1), ("solis", 1)]);
    let own = env.hold("korath", 0);
    env.app_state.active_users.set_pending_release_for_test("viewer", &[own.allocation_id]).await;
    let acquired = acquire_group_member(&env.app_state, env.request(&[], true)).await.expect("acquired");
    assert_eq!((acquired.index, acquired.tier), (0, CapacityTier::OwnRelease));
}

#[tokio::test]
async fn preemption_only_on_best_ranked_when_nothing_free() {
    let env = SelectionEnv::new(&[("korath", 1), ("solis", 1)]);
    let _a = env.hold("korath", 10);
    let _b = env.hold("solis", 10);
    let mut req = env.request(&[], false);
    req.priority = -5;
    let acquired = acquire_group_member(&env.app_state, req).await.expect("acquired");
    assert_eq!((acquired.index, acquired.tier), (0, CapacityTier::Preempt));
}

#[tokio::test]
async fn demoted_input_members_are_tried_last() {
    let env = SelectionEnv::new(&[("korath", 1), ("solis", 1)]);
    let demoted: [Arc<str>; 1] = ["korath".into()];
    let mut req = env.request(&[], true);
    req.demoted_inputs = &demoted;
    let acquired = acquire_group_member(&env.app_state, req).await.expect("acquired");
    assert_eq!((acquired.index, acquired.tier), (1, CapacityTier::Free));
}

#[tokio::test]
async fn grace_tier_skipped_when_disabled() {
    let env = SelectionEnv::new(&[("korath", 1)]);
    let _full = env.hold("korath", 0);
    let result = acquire_group_member(&env.app_state, env.request(&[], false)).await;
    assert!(matches!(result, Err(GroupSelectionFailure::Exhausted)));
}

#[tokio::test]
async fn all_members_exhausted_returns_exhausted_within_budget() {
    let mut env = SelectionEnv::new(&[("korath", 1), ("solis", 1)]);
    env.config.start.timeout_secs = 1;
    let _a = env.hold("korath", 10);
    let _a_grace = env
        .app_state
        .active_provider
        .try_acquire_connection_no_preempt(&"korath".into(), true, &addr(201), 10, ConnectionKind::Normal, None)
        .expect("grace");
    let _b = env.hold("solis", 10);
    let _b_grace = env
        .app_state
        .active_provider
        .try_acquire_connection_no_preempt(&"solis".into(), true, &addr(202), 10, ConnectionKind::Normal, None)
        .expect("grace");
    let before = env.slots_in_use();
    let started = tokio::time::Instant::now();
    let mut req = env.request(&[], true);
    req.priority = 10;
    let result = acquire_group_member(&env.app_state, req).await;
    assert!(matches!(result, Err(GroupSelectionFailure::Exhausted)));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_eq!(env.slots_in_use(), before);
}

#[tokio::test]
async fn representative_skips_member_without_configured_input() {
    let mut env = SelectionEnv::new(&[("korath", 1)]);
    env.group.members.insert(0, group_member("orun", "9", 9, 99));
    let (input, url) = group_representative(&env.app_state, &env.group).expect("representative");
    assert_eq!(input.name.as_ref(), "korath");
    assert_eq!(url, env.group.members[1].url.as_ref());
}

#[tokio::test]
async fn representative_of_group_without_resolvable_member_is_none() {
    let mut env = SelectionEnv::new(&[("korath", 1)]);
    env.group.members.clear();
    assert!(group_representative(&env.app_state, &env.group).is_none());
}

#[test]
fn member_stream_channel_carries_member_identity() {
    let env_group = FailoverGroupRecord {
        group_vid: VirtualId::new(7),
        key: "zdf".into(),
        origin: FailoverGroupOrigin::Auto,
        policy: FailoverGroupPolicy::Priority,
        orphaned: Vec::new(),
        members: vec![group_member("korath", "42", 42, 300)],
    };
    let base = shared::model::StreamChannel {
        target_id: 3,
        virtual_id: 7,
        input_name: "solis".intern(),
        ..shared::model::StreamChannel::default()
    };
    let channel = member_stream_channel(&base, &env_group, &env_group.members[0]);
    assert_eq!((channel.target_id, channel.virtual_id, channel.group_virtual_id), (3, 300, Some(7)));
    assert_eq!((channel.input_name.as_ref(), channel.provider_id), ("korath", 42));
    assert_eq!(channel.url.as_ref(), env_group.members[0].url.as_ref());
    assert_eq!(channel.title.as_ref(), "korath stream");
}

fn titled_group() -> FailoverGroupRecord {
    let mut first = group_member("korath", "42", 42, 300);
    first.title = "Representative".into();
    let mut second = group_member("solis", "7", 43, 301);
    second.title = "Selected Member".into();
    FailoverGroupRecord {
        group_vid: VirtualId::new(7),
        key: "zdf".into(),
        origin: FailoverGroupOrigin::Auto,
        policy: FailoverGroupPolicy::Priority,
        orphaned: Vec::new(),
        members: vec![first, second],
    }
}

#[test]
fn member_stream_channel_keeps_group_title_and_carries_member_identity() {
    let group = titled_group();
    let base = shared::model::StreamChannel {
        target_id: 3,
        virtual_id: 7,
        title: "Group Channel".into(),
        ..shared::model::StreamChannel::default()
    };
    let channel = member_stream_channel(&base, &group, &group.members[1]);
    assert_eq!(channel.title.as_ref(), "Group Channel");
    assert_eq!((channel.virtual_id, channel.group_virtual_id), (301, Some(7)));
    assert_eq!(channel.input_name.as_ref(), "solis");
    assert_eq!(channel.url.as_ref(), group.members[1].url.as_ref());
}

#[test]
fn member_stream_channel_empty_base_falls_back_to_representative() {
    let group = titled_group();
    let base = shared::model::StreamChannel { target_id: 3, virtual_id: 7, ..shared::model::StreamChannel::default() };
    let channel = member_stream_channel(&base, &group, &group.members[1]);
    assert_eq!(channel.title.as_ref(), "Representative");
    assert_eq!(channel.virtual_id, 301);
}

#[test]
fn member_stream_channel_keeps_preset_member_title_for_connect_failed_row() {
    let group = titled_group();
    let base = shared::model::StreamChannel {
        target_id: 3,
        virtual_id: 7,
        title: "Selected Member".into(),
        ..shared::model::StreamChannel::default()
    };
    let channel = member_stream_channel(&base, &group, &group.members[1]);
    assert_eq!(channel.title.as_ref(), "Selected Member");
    assert_eq!(channel.virtual_id, 301);
}

#[test]
fn member_open_channel_uses_member_title_and_keeps_group_channel() {
    let group = titled_group();
    let base = shared::model::StreamChannel {
        target_id: 3,
        virtual_id: 7,
        title: "Group Channel".into(),
        ..shared::model::StreamChannel::default()
    };
    let channel = member_stream_channel(&base, &group, &group.members[1]);
    let open_channel = member_open_channel(&channel, &group.members[1]);
    assert_eq!(open_channel.title.as_ref(), "Selected Member");
    assert_eq!((open_channel.virtual_id, open_channel.group_virtual_id), (301, Some(7)));
    assert_eq!(channel.title.as_ref(), "Group Channel");
}

#[tokio::test]
async fn group_playback_settings_apply_target_overrides_to_global_config() {
    let global = FailoverGroupsConfig {
        start: shared::model::FailoverGroupStartConfig { timeout_secs: 7, max_attempts: 2 },
        ..FailoverGroupsConfig::default()
    };
    let config = Config { failover_groups: global.clone(), ..Config::default() };
    let app_state = create_test_app_state_for_config(Arc::new(app_config_with_sources_and_config(
        SourcesConfig::default(),
        config,
    )));
    let plain = tuliprox_core::model::ConfigTarget::from(&shared::model::ConfigTargetDto::default());
    assert_eq!(group_playback_settings(&app_state, &plain), global.playback(None));

    let dto = shared::model::ConfigTargetDto {
        options: Some(shared::model::ConfigTargetOptions {
            failover_groups: Some(shared::model::FailoverGroupsTargetConfig {
                enabled: true,
                allow_provider_grace: Some(false),
                failover: Some(false),
                ..Default::default()
            }),
            ..Default::default()
        }),
        ..Default::default()
    };
    let target = tuliprox_core::model::ConfigTarget::from(&dto);
    let playback = group_playback_settings(&app_state, &target);
    assert_eq!(playback.start, global.start);
    assert!(!playback.allow_provider_grace);
    assert!(!playback.failover.enabled);
}

#[tokio::test]
async fn own_release_tier_respects_disabled_grace() {
    let env = SelectionEnv::new(&[("korath", 1), ("solis", 1)]);
    let own = env.hold("korath", 0);
    env.app_state.active_users.set_pending_release_for_test("viewer", &[own.allocation_id]).await;
    let acquired = acquire_group_member(&env.app_state, env.request(&[], false)).await.expect("acquired");
    assert_eq!((acquired.index, acquired.tier), (1, CapacityTier::Free));
}

#[tokio::test]
async fn selection_request_defaults_match_start_path() {
    let env = SelectionEnv::new(&[("korath", 1)]);
    let req = GroupSelectionRequest::new(
        &env.target,
        &env.group,
        env.config.start,
        &CLIENT_ADDR,
        "viewer",
        3,
        ConnectionKind::Normal,
    );
    assert_eq!(req.policy, env.group.policy);
    assert_eq!(req.mode, SelectionMode::Live);
    assert!(req.lease.is_none() && req.exclude.is_empty() && req.demoted_inputs.is_empty() && req.prefer.is_none());
    assert_eq!(req.only, None);
    assert!(req.allow_provider_grace && req.allow_preempt && !req.bypass_maintenance);
    assert_eq!((req.priority, req.username), (3, "viewer"));
}

#[tokio::test]
async fn config_order_reversed_changes_selected_member_without_changing_stored_group() {
    let env = SelectionEnv::new(&[("korath", 1), ("solis", 1)]);
    {
        let acquired = acquire_group_member(&env.app_state, env.request(&[], true)).await.expect("acquired");
        assert_eq!(acquired.index, 0);
    }

    env.install_auto_order(vec![static_selector("solis", "2"), static_selector("korath", "1")]);

    let acquired = acquire_group_member(&env.app_state, env.request(&[], true)).await.expect("acquired");
    assert_eq!(acquired.index, 1);
    drop(acquired);
    let stored_vids: Vec<VirtualId> = env.group.members.iter().map(|member| member.member_vid).collect();
    assert_eq!(stored_vids, vec![VirtualId::new(100), VirtualId::new(101)]);
    let (representative, _) = group_representative(&env.app_state, &env.group).expect("representative");
    assert_eq!(representative.name.as_ref(), "korath");
}

#[tokio::test]
async fn config_order_with_dynamic_selector_changes_selected_member_without_changing_stored_group() {
    let env = SelectionEnv::new(&[("korath", 1), ("solis", 1)]);
    {
        let acquired = acquire_group_member(&env.app_state, env.request(&[], true)).await.expect("acquired");
        assert_eq!(acquired.index, 0);
    }

    let dynamic = MemberSelectorDto { title: Some("solis stream".to_string()), ..MemberSelectorDto::default() };
    env.install_auto_order(vec![dynamic, static_selector("korath", "1")]);

    let acquired = acquire_group_member(&env.app_state, env.request(&[], true)).await.expect("acquired");
    assert_eq!(acquired.index, 1);
    drop(acquired);
    let stored_vids: Vec<VirtualId> = env.group.members.iter().map(|member| member.member_vid).collect();
    assert_eq!(stored_vids, vec![VirtualId::new(100), VirtualId::new(101)]);
    let (representative, _) = group_representative(&env.app_state, &env.group).expect("representative");
    assert_eq!(representative.name.as_ref(), "korath");
}

#[tokio::test]
async fn only_member_is_never_replaced_by_another_member() {
    let env = SelectionEnv::new(&[("korath", 1), ("solis", 1)]);
    let _full = env.hold("korath", 0);
    let _grace = env
        .app_state
        .active_provider
        .try_acquire_connection_no_preempt(&"korath".into(), true, &addr(202), 0, ConnectionKind::Normal, None)
        .expect("grace");
    let mut req = env.request(&[], true);
    req.only = Some(0);
    req.allow_preempt = false;
    let result = acquire_group_member(&env.app_state, req).await;
    assert!(matches!(result, Err(GroupSelectionFailure::Exhausted)));
}

#[tokio::test]
async fn only_member_is_tried_despite_open_circuit() {
    let env = SelectionEnv::new(&[("korath", 1), ("solis", 1)]);
    let key = member_key(&env.group.members[1]);
    for _ in 0..10 {
        if matches!(env.app_state.member_health.circuit_view(&key, std::time::Instant::now()), CircuitView::Open { .. })
        {
            break;
        }
        env.app_state.member_health.record_classified_failure(&key, FailureClass::Stream, std::time::Instant::now());
    }
    assert!(matches!(
        env.app_state.member_health.circuit_view(&key, std::time::Instant::now()),
        CircuitView::Open { .. }
    ));
    let mut req = env.request(&[], true);
    req.only = Some(1);
    let acquired = acquire_group_member(&env.app_state, req).await.expect("acquired");
    assert_eq!((acquired.index, acquired.tier), (1, CapacityTier::Free));
}

#[tokio::test]
async fn only_member_in_exclude_fails_at_once() {
    let mut env = SelectionEnv::new(&[("korath", 1), ("solis", 1)]);
    env.config.start.timeout_secs = 2;
    let exclude = [1usize];
    let mut req = env.request(&exclude, true);
    req.only = Some(1);
    let started = tokio::time::Instant::now();
    let result = acquire_group_member(&env.app_state, req).await;
    assert!(matches!(result, Err(GroupSelectionFailure::NoCandidate)));
    assert!(started.elapsed() < Duration::from_secs(1));
}

#[test]
fn only_viewers_of_the_shared_group_stream_follow_its_member() {
    let channel = StreamChannel {
        shared: true,
        item_type: PlaylistItemType::Live,
        target_id: 1,
        group_virtual_id: Some(100),
        ..StreamChannel::default()
    };
    let reads =
        |channel: &StreamChannel| crate::api::api_utils::failover_group::reads_shared_group_stream(channel, 1, 100);
    assert!(reads(&channel));
    assert!(!reads(&StreamChannel { shared: false, ..channel.clone() }));
    assert!(!reads(&StreamChannel { target_id: 2, ..channel.clone() }), "ids count within the target only");
    assert!(!reads(&StreamChannel { group_virtual_id: Some(101), ..channel.clone() }));
    assert!(!reads(&StreamChannel { item_type: PlaylistItemType::LiveHls, ..channel }), "it switches on its own");
}
