use super::support::{create_test_app_config, create_test_app_state_for_config, create_test_shared_target};
use crate::{
    api::api_utils::failover_group_hot_apply::{
        decide_hot_apply as decide_from_catalog, reapply_newer_overrides, try_hot_apply, HotApplyDecision,
        HotApplyGroupChange, HotApplyPlan,
    },
    model::{Config, ConfigSource, SourcesConfig},
    repository::{
        CatalogRecord, FailoverGroupMeta, FailoverGroupOrigin, FailoverGroupRecord, FailoverGroupSideFiles,
        FailoverGroupStore, FailoverGroupTargetData, GroupMember,
    },
};
use arc_swap::ArcSwap;
use shared::model::{
    AutoGroupOverrideDto, ChannelMemberRefDto, FailoverGroupPolicy, FailoverGroupsConfig, FailoverGroupsTargetConfig,
    ManualFailoverGroupDto, MemberSelectorDto, PlaylistItemType, TargetFailoverOverridesDto, VirtualId, XtreamCluster,
};
use std::sync::Arc;
use tuliprox_core::model::TargetOverridesEntry;

const TARGET: &str = "hot target";
const GROUP_VID: VirtualId = VirtualId(100);

fn member(vid: VirtualId, input: &str, stream_id: &str) -> GroupMember {
    GroupMember {
        member_vid: vid,
        input_name: Arc::from(input),
        provider_id: 0,
        input_stream_id: Arc::from(stream_id),
        url: Arc::from("http://provider.test/live"),
        item_type: PlaylistItemType::Live,
        cluster: XtreamCluster::Live,
        title: Arc::from("ZDF"),
        archive: None,
        epg_channel_id: None,
        additional_properties: None,
        input_url: Arc::from(""),
        upstream_user_agent: None,
        group: None,
    }
}

fn record(origin: FailoverGroupOrigin, key: &str, policy: FailoverGroupPolicy) -> FailoverGroupRecord {
    FailoverGroupRecord {
        group_vid: GROUP_VID,
        key: Arc::from(key),
        origin,
        policy,
        members: vec![member(VirtualId(1), "a", "1"), member(VirtualId(2), "b", "2"), member(VirtualId(3), "c", "3")],
        orphaned: Vec::new(),
    }
}

fn data(records: Vec<FailoverGroupRecord>) -> FailoverGroupTargetData {
    FailoverGroupTargetData {
        groups: records.into_iter().map(|record| (record.group_vid, Arc::new(record))).collect(),
        ..FailoverGroupTargetData::default()
    }
}

fn member_ref(input: &str, stream_id: &str) -> ChannelMemberRefDto {
    ChannelMemberRefDto { input: input.to_string(), stream_id: stream_id.to_string() }
}

fn auto_override(order: &[(&str, &str)]) -> AutoGroupOverrideDto {
    AutoGroupOverrideDto {
        auto_key: "zdf".to_string(),
        order: order.iter().map(|(input, id)| member_ref(input, id).into()).collect(),
        ..AutoGroupOverrideDto::default()
    }
}

fn pinned(mut ao: AutoGroupOverrideDto) -> AutoGroupOverrideDto {
    ao.name = Some("ZDF".to_string());
    ao.logo = Some("http://logo.test/zdf.png".to_string());
    ao.epg_channel_id = Some("zdf.de".to_string());
    ao.playlist_group = Some("Vollprogramm".to_string());
    ao
}

fn auto_section(ao: AutoGroupOverrideDto) -> TargetFailoverOverridesDto {
    TargetFailoverOverridesDto { auto_overrides: vec![ao], ..TargetFailoverOverridesDto::new(TARGET) }
}

fn manual(members: &[(&str, &str)]) -> ManualFailoverGroupDto {
    ManualFailoverGroupDto {
        id: "sport".to_string(),
        name: "Sport".to_string(),
        members: members.iter().map(|(input, id)| member_ref(input, id).into()).collect(),
        ..ManualFailoverGroupDto::default()
    }
}

fn manual_section(group: ManualFailoverGroupDto) -> TargetFailoverOverridesDto {
    TargetFailoverOverridesDto { groups: vec![group], ..TargetFailoverOverridesDto::new(TARGET) }
}

fn auto_config() -> FailoverGroupsConfig {
    FailoverGroupsConfig { policy: FailoverGroupPolicy::Auto, ..Default::default() }
}

fn auto_store() -> FailoverGroupTargetData {
    data(vec![record(FailoverGroupOrigin::AutoEdited, "zdf", FailoverGroupPolicy::Auto)])
}

fn manual_store() -> FailoverGroupTargetData {
    data(vec![record(FailoverGroupOrigin::Manual, "sport", FailoverGroupPolicy::Auto)])
}

fn vids(raw: &[u32]) -> Vec<VirtualId> { raw.iter().copied().map(VirtualId).collect() }

fn change(member_order: &[VirtualId], policy: FailoverGroupPolicy) -> HotApplyGroupChange {
    HotApplyGroupChange { group_vid: GROUP_VID, member_order: member_order.to_vec(), policy }
}

/// A decision on a target whose channel catalog is missing.
fn decide_hot_apply(
    applied: Option<&TargetFailoverOverridesDto>,
    next: &TargetFailoverOverridesDto,
    groups: &FailoverGroupTargetData,
    config: &FailoverGroupsConfig,
) -> HotApplyDecision {
    decide_from_catalog(applied, next, groups, config, Vec::new)
}

fn channel(input: &str, stream_id: &str, name: &str) -> CatalogRecord {
    CatalogRecord {
        member_ref: member_ref(input, stream_id),
        natural_key: Some(Arc::from("zdf")),
        dsl_forced: false,
        epg_channel_id: None,
        name: Arc::from(name),
        title: Arc::from(name),
        logo: Arc::from(""),
        playlist_group: Arc::from("News"),
        provider_id: 0,
        has_archive: false,
    }
}

/// The channels behind `record`, in the order of the playlist.
fn catalog() -> Vec<CatalogRecord> {
    vec![channel("a", "1", "ZDF SD"), channel("b", "2", "ZDF HD"), channel("c", "3", "ZDF UHD")]
}

/// The plan of a decision that must hot apply.
fn plan_of(decision: HotApplyDecision) -> HotApplyPlan {
    match decision {
        HotApplyDecision::Apply(plan) => plan,
        HotApplyDecision::NeedsReprocessing => panic!("the change must hot apply"),
    }
}

#[test]
fn order_only_change_hot_applies() {
    let applied = auto_section(auto_override(&[]));
    let next = auto_section(auto_override(&[("a", "1"), ("c", "3")]));
    match decide_hot_apply(Some(&applied), &next, &auto_store(), &auto_config()) {
        HotApplyDecision::Apply(HotApplyPlan { changes, .. }) => {
            assert_eq!(changes, vec![change(&[VirtualId(1), VirtualId(3), VirtualId(2)], FailoverGroupPolicy::Auto)]);
        }
        HotApplyDecision::NeedsReprocessing => panic!("order-only change must hot apply"),
    }
}

#[test]
fn policy_only_change_hot_applies() {
    let applied = auto_section(auto_override(&[]));
    let mut next_override = auto_override(&[]);
    next_override.policy = Some(FailoverGroupPolicy::Priority);
    let next = auto_section(next_override);
    match decide_hot_apply(Some(&applied), &next, &auto_store(), &auto_config()) {
        HotApplyDecision::Apply(HotApplyPlan { changes, .. }) => {
            assert_eq!(
                changes,
                vec![change(&[VirtualId(1), VirtualId(2), VirtualId(3)], FailoverGroupPolicy::Priority)]
            );
        }
        HotApplyDecision::NeedsReprocessing => panic!("policy-only change must hot apply"),
    }
}

#[test]
fn explicit_policy_equal_to_the_default_changes_nothing() {
    let applied = auto_section(auto_override(&[]));
    let mut next_override = auto_override(&[]);
    next_override.policy = Some(FailoverGroupPolicy::Auto);
    let next = auto_section(next_override);
    assert_eq!(
        decide_hot_apply(Some(&applied), &next, &auto_store(), &auto_config()),
        HotApplyDecision::Apply(HotApplyPlan::default())
    );
}

#[test]
fn representative_change_hot_applies_and_marks_display_stale() {
    let applied = auto_section(auto_override(&[]));
    let next = auto_section(auto_override(&[("b", "2")]));
    let plan = plan_of(decide_hot_apply(Some(&applied), &next, &auto_store(), &auto_config()));
    assert_eq!(plan.changes, vec![change(&[VirtualId(2), VirtualId(1), VirtualId(3)], FailoverGroupPolicy::Auto)]);
    assert_eq!(plan.display_stale, ["zdf"]);
}

#[test]
fn pinned_metadata_representative_change_is_not_display_stale() {
    let applied = auto_section(pinned(auto_override(&[])));
    let next = auto_section(pinned(auto_override(&[("b", "2")])));
    let plan = plan_of(decide_hot_apply(Some(&applied), &next, &auto_store(), &auto_config()));
    assert_eq!(plan.changes, vec![change(&[VirtualId(2), VirtualId(1), VirtualId(3)], FailoverGroupPolicy::Auto)]);
    assert_eq!(plan.display_stale.len(), 0);
}

#[test]
fn partly_pinned_metadata_representative_change_is_display_stale() {
    let mut applied_override = pinned(auto_override(&[]));
    applied_override.logo = None;
    let mut next_override = pinned(auto_override(&[("b", "2")]));
    next_override.logo = None;
    let plan = plan_of(decide_hot_apply(
        Some(&auto_section(applied_override)),
        &auto_section(next_override),
        &auto_store(),
        &auto_config(),
    ));
    assert_eq!(plan.display_stale, ["zdf"]);
}

#[test]
fn order_change_keeping_the_representative_is_not_display_stale() {
    let applied = auto_section(auto_override(&[]));
    let next = auto_section(auto_override(&[("a", "1"), ("c", "3")]));
    let plan = plan_of(decide_hot_apply(Some(&applied), &next, &auto_store(), &auto_config()));
    assert_eq!(plan.changes.len(), 1);
    assert_eq!(plan.display_stale.len(), 0);
}

#[test]
fn first_reorder_of_untouched_auto_group_hot_applies() {
    // The applied section has no override at all for the group: the default (empty) override is the base.
    let applied = TargetFailoverOverridesDto::new(TARGET);
    let next = auto_section(auto_override(&[("a", "1"), ("c", "3")]));
    let plan = plan_of(decide_hot_apply(Some(&applied), &next, &auto_store(), &auto_config()));
    assert_eq!(plan.changes, vec![change(&[VirtualId(1), VirtualId(3), VirtualId(2)], FailoverGroupPolicy::Auto)]);
}

#[test]
fn first_policy_change_of_untouched_auto_group_hot_applies() {
    let applied = TargetFailoverOverridesDto::new(TARGET);
    let mut next_override = auto_override(&[]);
    next_override.policy = Some(FailoverGroupPolicy::Priority);
    let plan = plan_of(decide_hot_apply(Some(&applied), &auto_section(next_override), &auto_store(), &auto_config()));
    assert_eq!(plan.changes, vec![change(&[VirtualId(1), VirtualId(2), VirtualId(3)], FailoverGroupPolicy::Priority)]);
}

#[test]
fn removing_policy_only_override_hot_applies() {
    let next = TargetFailoverOverridesDto::new(TARGET);
    let mut policy_only = auto_override(&[]);
    policy_only.policy = Some(FailoverGroupPolicy::Priority);
    let store = data(vec![record(FailoverGroupOrigin::AutoEdited, "zdf", FailoverGroupPolicy::Priority)]);
    let plan = plan_of(decide_hot_apply(Some(&auto_section(policy_only)), &next, &store, &auto_config()));
    assert_eq!(plan.changes, vec![change(&[VirtualId(1), VirtualId(2), VirtualId(3)], FailoverGroupPolicy::Auto)]);
}

#[test]
fn removing_an_order_override_needs_reprocessing_while_the_natural_order_is_unknown() {
    // The applied override moved "c" to the front; where "c" belongs naturally is not stored.
    let applied = auto_section(auto_override(&[("c", "3")]));
    let next = TargetFailoverOverridesDto::new(TARGET);
    let store = data(vec![FailoverGroupRecord {
        members: vec![member(VirtualId(3), "c", "3"), member(VirtualId(1), "a", "1"), member(VirtualId(2), "b", "2")],
        ..record(FailoverGroupOrigin::AutoEdited, "zdf", FailoverGroupPolicy::Auto)
    }]);
    assert_eq!(decide_hot_apply(Some(&applied), &next, &store, &auto_config()), HotApplyDecision::NeedsReprocessing);
}

#[test]
fn removing_an_empty_override_applies_nothing() {
    let applied = auto_section(auto_override(&[]));
    let next = TargetFailoverOverridesDto::new(TARGET);
    assert_eq!(
        decide_hot_apply(Some(&applied), &next, &auto_store(), &auto_config()),
        HotApplyDecision::Apply(HotApplyPlan::default())
    );
}

#[test]
fn reordered_override_entries_do_not_force_reprocessing() {
    let rtl_record = FailoverGroupRecord {
        group_vid: VirtualId(101),
        ..record(FailoverGroupOrigin::AutoEdited, "rtl", FailoverGroupPolicy::Auto)
    };
    let store = data(vec![record(FailoverGroupOrigin::AutoEdited, "zdf", FailoverGroupPolicy::Auto), rtl_record]);
    let rtl = |order: &[(&str, &str)]| AutoGroupOverrideDto { auto_key: "rtl".to_string(), ..auto_override(order) };
    let applied = TargetFailoverOverridesDto {
        auto_overrides: vec![auto_override(&[]), rtl(&[])],
        ..TargetFailoverOverridesDto::new(TARGET)
    };
    // The entries come in the other order and only "rtl" changes its member order.
    let next = TargetFailoverOverridesDto {
        auto_overrides: vec![rtl(&[("a", "1"), ("c", "3")]), auto_override(&[])],
        ..TargetFailoverOverridesDto::new(TARGET)
    };
    let plan = plan_of(decide_hot_apply(Some(&applied), &next, &store, &auto_config()));
    assert_eq!(
        plan.changes,
        vec![HotApplyGroupChange {
            group_vid: VirtualId(101),
            member_order: vids(&[1, 3, 2]),
            policy: FailoverGroupPolicy::Auto,
        }]
    );
}

#[test]
fn duplicate_override_keys_need_reprocessing() {
    let applied = auto_section(auto_override(&[]));
    let next = TargetFailoverOverridesDto {
        auto_overrides: vec![auto_override(&[("a", "1")]), auto_override(&[("c", "3")])],
        ..TargetFailoverOverridesDto::new(TARGET)
    };
    assert_eq!(
        decide_hot_apply(Some(&applied), &next, &auto_store(), &auto_config()),
        HotApplyDecision::NeedsReprocessing
    );
}

#[test]
fn membership_change_needs_reprocessing() {
    let applied = auto_section(auto_override(&[]));
    let mut removed = auto_override(&[]);
    removed.remove = vec![member_ref("c", "3")];
    let mut added = auto_override(&[]);
    added.add = vec![member_ref("d", "4")];
    let mut dissolved = auto_override(&[]);
    dissolved.disabled = true;
    let mut renamed = auto_override(&[]);
    renamed.name = Some("Zweites".to_string());
    for next_override in [removed, added, dissolved, renamed] {
        assert_eq!(
            decide_hot_apply(Some(&applied), &auto_section(next_override), &auto_store(), &auto_config()),
            HotApplyDecision::NeedsReprocessing
        );
    }
}

#[test]
fn added_exclusions_or_manual_groups_need_reprocessing() {
    let applied = auto_section(auto_override(&[]));
    let mut excluded = auto_section(auto_override(&[]));
    excluded.excluded = vec![member_ref("z", "9")];
    let with_manual = TargetFailoverOverridesDto { groups: vec![manual(&[])], ..applied.clone() };
    for next in [excluded, with_manual] {
        assert_eq!(
            decide_hot_apply(Some(&applied), &next, &auto_store(), &auto_config()),
            HotApplyDecision::NeedsReprocessing
        );
    }
}

#[test]
fn unknown_applied_section_needs_reprocessing() {
    let next = auto_section(auto_override(&[("a", "1"), ("c", "3")]));
    assert_eq!(decide_hot_apply(None, &next, &auto_store(), &auto_config()), HotApplyDecision::NeedsReprocessing);
}

#[test]
fn group_missing_from_the_store_needs_reprocessing() {
    let applied = auto_section(auto_override(&[]));
    let next = auto_section(auto_override(&[("a", "1"), ("c", "3")]));
    assert_eq!(
        decide_hot_apply(Some(&applied), &next, &FailoverGroupTargetData::default(), &auto_config()),
        HotApplyDecision::NeedsReprocessing
    );
    let other_origin = data(vec![record(FailoverGroupOrigin::Manual, "zdf", FailoverGroupPolicy::Auto)]);
    assert_eq!(
        decide_hot_apply(Some(&applied), &next, &other_origin, &auto_config()),
        HotApplyDecision::NeedsReprocessing
    );
}

#[test]
fn equal_sections_apply_nothing() {
    let section = auto_section(auto_override(&[("a", "1")]));
    assert_eq!(
        decide_hot_apply(Some(&section), &section, &auto_store(), &auto_config()),
        HotApplyDecision::Apply(HotApplyPlan::default())
    );
}

#[test]
fn partial_order_that_drops_a_previously_ordered_member_needs_reprocessing() {
    // The stored order puts "b" and "c" first, so the natural order of "c" is not known any more.
    let applied = auto_section(auto_override(&[("b", "2"), ("c", "3")]));
    let next = auto_section(auto_override(&[("b", "2")]));
    let store = data(vec![FailoverGroupRecord {
        members: vec![member(VirtualId(2), "b", "2"), member(VirtualId(3), "c", "3"), member(VirtualId(1), "a", "1")],
        ..record(FailoverGroupOrigin::AutoEdited, "zdf", FailoverGroupPolicy::Auto)
    }]);
    assert_eq!(decide_hot_apply(Some(&applied), &next, &store, &auto_config()), HotApplyDecision::NeedsReprocessing);
}

#[test]
fn partial_order_extending_a_previous_order_hot_applies() {
    let applied = auto_section(auto_override(&[("b", "2")]));
    let next = auto_section(auto_override(&[("b", "2"), ("c", "3")]));
    let store = data(vec![FailoverGroupRecord {
        members: vec![member(VirtualId(2), "b", "2"), member(VirtualId(1), "a", "1"), member(VirtualId(3), "c", "3")],
        ..record(FailoverGroupOrigin::AutoEdited, "zdf", FailoverGroupPolicy::Auto)
    }]);
    match decide_hot_apply(Some(&applied), &next, &store, &auto_config()) {
        HotApplyDecision::Apply(HotApplyPlan { changes, .. }) => {
            assert_eq!(changes, vec![change(&[VirtualId(2), VirtualId(3), VirtualId(1)], FailoverGroupPolicy::Auto)]);
        }
        HotApplyDecision::NeedsReprocessing => panic!("extending the order must hot apply"),
    }
}

#[test]
fn manual_group_order_change_keeping_the_first_member_hot_applies() {
    let applied = manual_section(manual(&[("a", "1"), ("b", "2"), ("c", "3")]));
    let next = manual_section(manual(&[("a", "1"), ("c", "3"), ("b", "2")]));
    match decide_hot_apply(Some(&applied), &next, &manual_store(), &auto_config()) {
        HotApplyDecision::Apply(HotApplyPlan { changes, .. }) => {
            assert_eq!(changes, vec![change(&[VirtualId(1), VirtualId(3), VirtualId(2)], FailoverGroupPolicy::Auto)]);
        }
        HotApplyDecision::NeedsReprocessing => panic!("manual reorder must hot apply"),
    }
}

#[test]
fn manual_group_new_first_member_hot_applies_and_is_display_stale_unless_pinned() {
    let applied = manual_section(manual(&[("a", "1"), ("b", "2"), ("c", "3")]));
    let next = manual_section(manual(&[("c", "3"), ("a", "1"), ("b", "2")]));
    let plan = plan_of(decide_hot_apply(Some(&applied), &next, &manual_store(), &auto_config()));
    assert_eq!(plan.changes, vec![change(&[VirtualId(3), VirtualId(1), VirtualId(2)], FailoverGroupPolicy::Auto)]);
    assert_eq!(plan.display_stale, ["sport"]);

    let pin = |mut group: ManualFailoverGroupDto| {
        group.logo = Some("http://logo.test/sport.png".to_string());
        group.epg_channel_id = Some("sport.de".to_string());
        group.playlist_group = Some("Sport".to_string());
        group
    };
    let applied = manual_section(pin(manual(&[("a", "1"), ("b", "2"), ("c", "3")])));
    let next = manual_section(pin(manual(&[("c", "3"), ("a", "1"), ("b", "2")])));
    let plan = plan_of(decide_hot_apply(Some(&applied), &next, &manual_store(), &auto_config()));
    assert_eq!(plan.changes, vec![change(&[VirtualId(3), VirtualId(1), VirtualId(2)], FailoverGroupPolicy::Auto)]);
    assert_eq!(plan.display_stale.len(), 0);
}

#[test]
fn manual_group_membership_change_needs_reprocessing() {
    let applied = manual_section(manual(&[("a", "1"), ("b", "2"), ("c", "3")]));
    let next = manual_section(manual(&[("a", "1"), ("b", "2")]));
    assert_eq!(
        decide_hot_apply(Some(&applied), &next, &manual_store(), &auto_config()),
        HotApplyDecision::NeedsReprocessing
    );
}

struct HotApplyEnv {
    app_state: Arc<crate::api::model::AppState>,
    target_path: std::path::PathBuf,
    dir: tempfile::TempDir,
}

fn env_with_store(applied: &TargetFailoverOverridesDto, etag: &str) -> HotApplyEnv {
    let dir = tempfile::TempDir::new().expect("temp dir");
    let mut target = create_test_shared_target();
    target.name = TARGET.to_string();
    target.execution_plan.failover_groups = Some(FailoverGroupsTargetConfig { enabled: true, ..Default::default() });

    let mut app_config = create_test_app_config();
    app_config.config = Arc::new(ArcSwap::from_pointee(Config {
        storage_dir: dir.path().to_string_lossy().into_owned(),
        failover_groups: auto_config(),
        ..Config::default()
    }));
    app_config.sources = Arc::new(ArcSwap::from_pointee(SourcesConfig {
        sources: vec![ConfigSource { inputs: Vec::new(), targets: vec![Arc::new(target)] }],
        ..SourcesConfig::default()
    }));
    let app_state = create_test_app_state_for_config(Arc::new(app_config));

    let target_path = dir.path().join(TARGET.replace(' ', "_"));
    std::fs::create_dir_all(&target_path).expect("target dir");
    let meta = FailoverGroupMeta {
        overrides_etag: Some(Arc::from(etag)),
        applied_overrides: Some(applied.clone()),
        ..FailoverGroupMeta::default()
    };
    FailoverGroupStore::write(
        &target_path,
        &[record(FailoverGroupOrigin::AutoEdited, "zdf", FailoverGroupPolicy::Auto)],
        &[],
        Some(FailoverGroupSideFiles { catalog: &[], meta: &meta }),
    )
    .expect("store written");
    HotApplyEnv { app_state, target_path, dir }
}

fn entry(overrides: TargetFailoverOverridesDto, etag: &str) -> TargetOverridesEntry {
    TargetOverridesEntry {
        overrides,
        file: std::path::PathBuf::from("failover.yml"),
        etag: Arc::from(etag),
        findings: Vec::new(),
    }
}

/// Makes `next` the loaded section, like a save or a reload does, and applies it.
async fn save_and_apply(env: &HotApplyEnv, next: &TargetOverridesEntry) -> bool {
    let mut snapshot = (*env.app_state.app_config.failover.load_full()).clone();
    snapshot.sections.insert(TARGET.into(), Arc::new(next.clone()));
    env.app_state.app_config.failover.store(Arc::new(snapshot));
    try_hot_apply(&env.app_state, TARGET, next).await
}

#[tokio::test]
async fn hot_apply_updates_store_meta_and_cache_generation() {
    let applied = auto_section(auto_override(&[]));
    let env = env_with_store(&applied, "etag-1");
    let mut next_override = auto_override(&[("a", "1"), ("c", "3")]);
    next_override.policy = Some(FailoverGroupPolicy::Priority);
    let next = entry(auto_section(next_override), "etag-2");

    let generation = env.app_state.playlists.failover_group_generation(TARGET);
    assert!(save_and_apply(&env, &next).await);

    let stored = FailoverGroupStore::read_group(&env.target_path, GROUP_VID).expect("read").expect("group");
    assert_eq!(stored.members.iter().map(|m| m.member_vid).collect::<Vec<_>>(), vids(&[1, 3, 2]));
    assert_eq!(stored.policy, FailoverGroupPolicy::Priority);
    let meta = FailoverGroupStore::read_meta(&env.target_path).expect("meta");
    assert_eq!(meta.overrides_etag.as_deref(), Some("etag-2"));
    assert_eq!(meta.applied_overrides.as_ref(), Some(&next.overrides));
    assert_eq!(env.app_state.playlists.failover_group_generation(TARGET), generation + 1);

    // The member index still resolves every member of the reordered group.
    let (_, idx) = FailoverGroupStore::read_member(&env.target_path, VirtualId(3)).expect("read").expect("member");
    assert_eq!(idx, 1);

    // The next decision diffs against the section that was just applied.
    let mut after_override = auto_override(&[("a", "1"), ("b", "2"), ("c", "3")]);
    after_override.policy = Some(FailoverGroupPolicy::Priority);
    let after = entry(auto_section(after_override), "etag-3");
    assert!(save_and_apply(&env, &after).await);
    let stored = FailoverGroupStore::read_group(&env.target_path, GROUP_VID).expect("read").expect("group");
    assert_eq!(stored.members.iter().map(|m| m.member_vid).collect::<Vec<_>>(), vids(&[1, 2, 3]));
    let meta = FailoverGroupStore::read_meta(&env.target_path).expect("meta");
    assert_eq!(meta.overrides_etag.as_deref(), Some("etag-3"));
}

#[tokio::test]
async fn a_section_saved_during_an_update_is_applied_after_it() {
    let old = auto_section(auto_override(&[]));
    // The store as the update published it, grouped with the section from before the save.
    let env = env_with_store(&old, "etag-1");
    let saved = entry(auto_section(auto_override(&[("a", "1"), ("c", "3")])), "etag-2");
    let mut snapshot = (*env.app_state.app_config.failover.load_full()).clone();
    snapshot.sections.insert(TARGET.into(), Arc::new(saved));
    env.app_state.app_config.failover.store(Arc::new(snapshot));
    let mut events = env.app_state.event_manager.get_event_channel();

    reapply_newer_overrides(&env.app_state).await;

    let stored = FailoverGroupStore::read_group(&env.target_path, GROUP_VID).expect("read").expect("group");
    assert_eq!(stored.members.iter().map(|m| m.member_vid).collect::<Vec<_>>(), vids(&[1, 3, 2]));
    match events.try_recv() {
        Ok(crate::api::model::EventMessage::FailoverOverridesChanged { targets }) => {
            assert_eq!(targets, vec![TARGET.to_string()]);
        }
        other => panic!("expected the overrides event, got {other:?}"),
    }

    // Nothing newer is left, so the next update tells nobody.
    reapply_newer_overrides(&env.app_state).await;
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn structural_change_is_not_hot_applied() {
    let applied = auto_section(auto_override(&[]));
    let env = env_with_store(&applied, "etag-1");
    let mut removal = auto_override(&[]);
    removal.remove = vec![member_ref("c", "3")];
    let next = entry(auto_section(removal), "etag-2");

    let generation = env.app_state.playlists.failover_group_generation(TARGET);
    assert!(!save_and_apply(&env, &next).await);

    let stored = FailoverGroupStore::read_group(&env.target_path, GROUP_VID).expect("read").expect("group");
    assert_eq!(stored.members.iter().map(|m| m.member_vid).collect::<Vec<_>>(), vids(&[1, 2, 3]));
    let meta = FailoverGroupStore::read_meta(&env.target_path).expect("meta");
    assert_eq!(meta.overrides_etag.as_deref(), Some("etag-1"));
    assert_eq!(meta.applied_overrides.as_ref(), Some(&applied));
    assert_eq!(env.app_state.playlists.failover_group_generation(TARGET), generation);
}

#[tokio::test]
async fn hot_apply_without_a_stored_applied_section_is_refused() {
    let applied = auto_section(auto_override(&[]));
    let env = env_with_store(&applied, "etag-1");
    let meta = FailoverGroupMeta::default();
    FailoverGroupStore::write_meta(&env.target_path, &meta).expect("meta reset");
    let next = entry(auto_section(auto_override(&[("a", "1"), ("c", "3")])), "etag-2");
    assert!(!save_and_apply(&env, &next).await);
}

#[tokio::test]
async fn update_order_and_policy_rejects_incomplete_member_order() {
    let applied = auto_section(auto_override(&[]));
    let env = env_with_store(&applied, "etag-1");
    let bad = [change(&[VirtualId(1), VirtualId(2)], FailoverGroupPolicy::Auto)];
    assert!(FailoverGroupStore::update_order_and_policy(&env.target_path, &bad).is_err());
    let unknown = [change(&[VirtualId(1), VirtualId(2), VirtualId(9)], FailoverGroupPolicy::Auto)];
    assert!(FailoverGroupStore::update_order_and_policy(&env.target_path, &unknown).is_err());
    let stored = FailoverGroupStore::read_group(&env.target_path, GROUP_VID).expect("read").expect("group");
    assert_eq!(stored.members.iter().map(|m| m.member_vid).collect::<Vec<_>>(), vids(&[1, 2, 3]));
}

#[tokio::test]
async fn failover_order_change_hot_applies_on_reload() {
    let applied = auto_section(auto_override(&[]));
    let env = env_with_store(&applied, "etag-1");
    let config_dir = env.dir.path().join("conf");
    std::fs::create_dir_all(&config_dir).expect("config dir");
    let mut paths = (*env.app_state.app_config.paths.load_full()).clone();
    paths.config_path = config_dir.to_string_lossy().into_owned();
    env.app_state.app_config.paths.store(Arc::new(paths));

    let failover_file = config_dir.join("failover.yml");
    let source = tuliprox_core::utils::FailoverSource::File(failover_file.clone());
    env.app_state
        .app_config
        .failover
        .store(Arc::new(tuliprox_core::model::FailoverOverrides { source: Some(source), ..Default::default() }));
    std::fs::write(
        &failover_file,
        format!(
            "version: 1\ntargets:\n  - target: {TARGET}\n    auto_overrides:\n      - auto_key: zdf\n        order:\n          - {{ input: a, stream_id: \"1\" }}\n          - {{ input: c, stream_id: \"3\" }}\n"
        ),
    )
    .expect("failover file");
    let mut events = env.app_state.event_manager.get_event_channel();
    let generation = env.app_state.playlists.failover_group_generation(TARGET);

    crate::api::config_file::ConfigFile::Failover.reload(&failover_file, &env.app_state).await.expect("reload");

    let stored = FailoverGroupStore::read_group(&env.target_path, GROUP_VID).expect("read").expect("group");
    assert_eq!(stored.members.iter().map(|m| m.member_vid).collect::<Vec<_>>(), vids(&[1, 3, 2]));
    let snapshot = env.app_state.app_config.failover.load_full();
    let reloaded = snapshot.sections.get(TARGET).expect("section loaded");
    let meta = FailoverGroupStore::read_meta(&env.target_path).expect("meta");
    assert_eq!(meta.overrides_etag.as_deref(), Some(reloaded.etag.as_ref()));
    assert_eq!(env.app_state.playlists.failover_group_generation(TARGET), generation + 1);
    match events.try_recv() {
        Ok(crate::api::model::EventMessage::FailoverOverridesChanged { targets }) => {
            assert_eq!(targets, vec![TARGET.to_string()]);
        }
        other => panic!("expected the overrides event, got {other:?}"),
    }
}

#[tokio::test]
async fn representative_change_is_hot_applied_and_listed_as_display_stale() {
    let applied = auto_section(auto_override(&[]));
    let env = env_with_store(&applied, "etag-1");
    let next = entry(auto_section(auto_override(&[("b", "2")])), "etag-2");

    assert!(save_and_apply(&env, &next).await);

    let stored = FailoverGroupStore::read_group(&env.target_path, GROUP_VID).expect("read").expect("group");
    assert_eq!(stored.members.iter().map(|m| m.member_vid).collect::<Vec<_>>(), vids(&[2, 1, 3]));
    let meta = FailoverGroupStore::read_meta(&env.target_path).expect("meta");
    assert_eq!(meta.overrides_etag.as_deref(), Some("etag-2"));
    assert_eq!(meta.applied_overrides.as_ref(), Some(&next.overrides));
    assert_eq!(meta.display_stale_groups, ["zdf"]);

    // A later order-only change keeps the marker until a playlist update publishes the representative.
    let later = entry(auto_section(auto_override(&[("b", "2"), ("c", "3")])), "etag-3");
    assert!(save_and_apply(&env, &later).await);
    let meta = FailoverGroupStore::read_meta(&env.target_path).expect("meta");
    assert_eq!(meta.display_stale_groups, ["zdf"]);
}

#[tokio::test]
async fn pinned_metadata_representative_change_leaves_the_store_not_display_stale() {
    let applied = auto_section(pinned(auto_override(&[])));
    let env = env_with_store(&applied, "etag-1");
    let next = entry(auto_section(pinned(auto_override(&[("b", "2")]))), "etag-2");

    assert!(save_and_apply(&env, &next).await);

    let stored = FailoverGroupStore::read_group(&env.target_path, GROUP_VID).expect("read").expect("group");
    assert_eq!(stored.members.iter().map(|m| m.member_vid).collect::<Vec<_>>(), vids(&[2, 1, 3]));
    assert_eq!(FailoverGroupStore::read_meta(&env.target_path).expect("meta").display_stale_groups.len(), 0);
}

fn dynamic_selector(name: &str) -> MemberSelectorDto {
    MemberSelectorDto { name: Some(name.to_string()), ..Default::default() }
}

#[test]
fn an_order_with_rules_needs_reprocessing_without_a_catalog() {
    let dyn_sel = dynamic_selector("Sport HD");
    let static_a: MemberSelectorDto = member_ref("a", "1").into();
    let static_b: MemberSelectorDto = member_ref("b", "2").into();
    let static_c: MemberSelectorDto = member_ref("c", "3").into();

    let mut dyn_group_old = manual(&[]);
    dyn_group_old.members = vec![dyn_sel.clone(), static_b.clone(), static_c.clone()];
    let mut dyn_group_reordered = manual(&[]);
    dyn_group_reordered.members = vec![static_b.clone(), dyn_sel.clone(), static_c.clone()];
    let mut dyn_group_policy = dyn_group_old.clone();
    dyn_group_policy.policy = Some(FailoverGroupPolicy::Priority);

    // Nothing tells which members the rule stands for.
    assert_eq!(
        decide_hot_apply(
            Some(&manual_section(dyn_group_old.clone())),
            &manual_section(dyn_group_reordered),
            &manual_store(),
            &auto_config(),
        ),
        HotApplyDecision::NeedsReprocessing
    );
    let plan = plan_of(decide_hot_apply(
        Some(&manual_section(dyn_group_old.clone())),
        &manual_section(dyn_group_policy),
        &manual_store(),
        &auto_config(),
    ));
    assert_eq!(plan.changes, vec![change(&vids(&[1, 2, 3]), FailoverGroupPolicy::Priority)]);

    // Replacing a dynamic selector with a static one (or vice versa) also needs reprocessing.
    let static_group = manual(&[("a", "1"), ("b", "2"), ("c", "3")]);
    assert_eq!(
        decide_hot_apply(
            Some(&manual_section(dyn_group_old.clone())),
            &manual_section(static_group.clone()),
            &manual_store(),
            &auto_config(),
        ),
        HotApplyDecision::NeedsReprocessing
    );
    assert_eq!(
        decide_hot_apply(
            Some(&manual_section(static_group)),
            &manual_section(dyn_group_old.clone()),
            &manual_store(),
            &auto_config(),
        ),
        HotApplyDecision::NeedsReprocessing
    );

    // An unchanged manual group with dynamic selectors does not block another static group from hot applying.
    let mut static_two = manual(&[("a", "1"), ("b", "2")]);
    static_two.id = "news".to_string();
    let mut static_two_reordered = manual(&[("b", "2"), ("a", "1")]);
    static_two_reordered.id = "news".to_string();
    let news_record = FailoverGroupRecord {
        group_vid: VirtualId(101),
        key: Arc::from("news"),
        origin: FailoverGroupOrigin::Manual,
        policy: FailoverGroupPolicy::Auto,
        members: vec![member(VirtualId(11), "a", "1"), member(VirtualId(12), "b", "2")],
        orphaned: Vec::new(),
    };
    let store = data(vec![record(FailoverGroupOrigin::Manual, "sport", FailoverGroupPolicy::Auto), news_record]);
    let applied = TargetFailoverOverridesDto {
        groups: vec![dyn_group_old.clone(), static_two],
        ..TargetFailoverOverridesDto::new(TARGET)
    };
    let next = TargetFailoverOverridesDto {
        groups: vec![dyn_group_old, static_two_reordered],
        ..TargetFailoverOverridesDto::new(TARGET)
    };
    let plan = plan_of(decide_hot_apply(Some(&applied), &next, &store, &auto_config()));
    assert_eq!(
        plan.changes,
        vec![HotApplyGroupChange {
            group_vid: VirtualId(101),
            member_order: vids(&[12, 11]),
            policy: FailoverGroupPolicy::Auto,
        }]
    );
    let _ = static_a;
}

#[test]
fn manual_group_shared_toggle_change_needs_reprocessing() {
    let applied_unshared = manual(&[("a", "1"), ("b", "2"), ("c", "3")]);
    let mut next_shared = applied_unshared.clone();
    next_shared.shared = true;

    assert_eq!(
        decide_hot_apply(
            Some(&manual_section(applied_unshared.clone())),
            &manual_section(next_shared.clone()),
            &manual_store(),
            &auto_config(),
        ),
        HotApplyDecision::NeedsReprocessing
    );
    assert_eq!(
        decide_hot_apply(
            Some(&manual_section(next_shared.clone())),
            &manual_section(applied_unshared),
            &manual_store(),
            &auto_config(),
        ),
        HotApplyDecision::NeedsReprocessing
    );

    // Reordering a shared group whose `shared` flag did not change still hot applies.
    let mut reordered_shared = manual(&[("a", "1"), ("c", "3"), ("b", "2")]);
    reordered_shared.shared = true;
    let plan = plan_of(decide_hot_apply(
        Some(&manual_section(next_shared)),
        &manual_section(reordered_shared),
        &manual_store(),
        &auto_config(),
    ));
    assert_eq!(plan.changes, vec![change(&[VirtualId(1), VirtualId(3), VirtualId(2)], FailoverGroupPolicy::Auto)]);
}

#[test]
fn an_auto_order_with_rules_needs_reprocessing_without_a_catalog() {
    let dyn_sel = dynamic_selector("ZDF HD");
    let mut dyn_override = auto_override(&[]);
    dyn_override.order = vec![dyn_sel.clone(), member_ref("b", "2").into()];

    let static_override = auto_override(&[("a", "1")]);

    // Dynamic selector in new order -> NeedsReprocessing.
    assert_eq!(
        decide_hot_apply(
            Some(&auto_section(static_override.clone())),
            &auto_section(dyn_override.clone()),
            &auto_store(),
            &auto_config(),
        ),
        HotApplyDecision::NeedsReprocessing
    );

    // Dynamic selector in old order -> NeedsReprocessing.
    assert_eq!(
        decide_hot_apply(
            Some(&auto_section(dyn_override.clone())),
            &auto_section(static_override),
            &auto_store(),
            &auto_config(),
        ),
        HotApplyDecision::NeedsReprocessing
    );
    let mut dyn_policy = dyn_override.clone();
    dyn_policy.policy = Some(FailoverGroupPolicy::Priority);
    let plan = plan_of(decide_hot_apply(
        Some(&auto_section(dyn_override.clone())),
        &auto_section(dyn_policy),
        &auto_store(),
        &auto_config(),
    ));
    assert_eq!(plan.changes, vec![change(&vids(&[1, 2, 3]), FailoverGroupPolicy::Priority)]);

    // Unchanged dynamic auto override does not block a static auto override from hot applying.
    let rtl_record = FailoverGroupRecord {
        group_vid: VirtualId(101),
        ..record(FailoverGroupOrigin::AutoEdited, "rtl", FailoverGroupPolicy::Auto)
    };
    let store = data(vec![record(FailoverGroupOrigin::AutoEdited, "zdf", FailoverGroupPolicy::Auto), rtl_record]);
    let rtl = |order: &[(&str, &str)]| AutoGroupOverrideDto { auto_key: "rtl".to_string(), ..auto_override(order) };
    let applied = TargetFailoverOverridesDto {
        auto_overrides: vec![dyn_override.clone(), rtl(&[])],
        ..TargetFailoverOverridesDto::new(TARGET)
    };
    let next = TargetFailoverOverridesDto {
        auto_overrides: vec![dyn_override, rtl(&[("a", "1"), ("c", "3")])],
        ..TargetFailoverOverridesDto::new(TARGET)
    };
    let plan = plan_of(decide_hot_apply(Some(&applied), &next, &store, &auto_config()));
    assert_eq!(
        plan.changes,
        vec![HotApplyGroupChange {
            group_vid: VirtualId(101),
            member_order: vids(&[1, 3, 2]),
            policy: FailoverGroupPolicy::Auto,
        }]
    );
}

#[test]
fn an_order_with_rules_hot_applies_from_the_catalog() {
    let order = |selectors: Vec<MemberSelectorDto>| AutoGroupOverrideDto { order: selectors, ..auto_override(&[]) };
    let regex = MemberSelectorDto { name_regex: Some("UHD$".to_string()), ..Default::default() };
    let first = member_ref("a", "1");

    // Applied section, the order it left in the store, new section, expected order.
    for (applied, stored_order, next, expected) in [
        (order(vec![]), [1, 2, 3], order(vec![dynamic_selector("ZDF HD")]), [2, 1, 3]),
        (order(vec![dynamic_selector("ZDF HD")]), [2, 1, 3], order(vec![regex.clone(), first.into()]), [3, 1, 2]),
        (order(vec![regex]), [3, 1, 2], order(vec![]), [1, 2, 3]),
        // Without a rule, but the natural order of the member placed before is not stored with the group.
        (auto_override(&[("c", "3")]), [3, 1, 2], auto_override(&[("b", "2")]), [2, 1, 3]),
    ] {
        let mut stored = record(FailoverGroupOrigin::AutoEdited, "zdf", FailoverGroupPolicy::Auto);
        let place = |vid: VirtualId| vids(&stored_order).iter().position(|placed| *placed == vid);
        stored.members.sort_by_key(|member| place(member.member_vid));
        let decision = decide_from_catalog(
            Some(&auto_section(applied)),
            &auto_section(next),
            &data(vec![stored]),
            &auto_config(),
            catalog,
        );
        assert_eq!(plan_of(decision).changes, vec![change(&vids(&expected), FailoverGroupPolicy::Auto)]);
    }
}

#[test]
fn a_manual_group_with_rules_hot_applies_from_the_catalog() {
    let group = |members: Vec<MemberSelectorDto>| manual_section(ManualFailoverGroupDto { members, ..manual(&[]) });
    let (hd, sd) = (dynamic_selector("ZDF HD"), dynamic_selector("ZDF SD"));
    let uhd: MemberSelectorDto = member_ref("c", "3").into();
    let applied = group(vec![sd.clone(), hd.clone(), uhd.clone()]);
    let next = group(vec![uhd, hd, sd]);

    let decision = decide_from_catalog(Some(&applied), &next, &manual_store(), &auto_config(), catalog);
    assert_eq!(plan_of(decision).changes, vec![change(&vids(&[3, 2, 1]), FailoverGroupPolicy::Auto)]);

    // A channel the stored group does not have: the stored members and the catalog are of different updates.
    let more = || catalog().into_iter().chain([channel("d", "4", "ZDF HD")]).collect();
    let decision = decide_from_catalog(Some(&applied), &next, &manual_store(), &auto_config(), more);
    assert_eq!(decision, HotApplyDecision::NeedsReprocessing);
}

#[test]
fn the_catalog_is_only_read_for_an_order_the_members_do_not_tell() {
    let applied = auto_section(auto_override(&[]));
    let next = auto_section(auto_override(&[("b", "2")]));
    let decision = decide_from_catalog(Some(&applied), &next, &auto_store(), &auto_config(), || {
        panic!("a fixed order needs no catalog")
    });
    assert_eq!(plan_of(decision).changes, vec![change(&vids(&[2, 1, 3]), FailoverGroupPolicy::Auto)]);
}

#[tokio::test]
async fn an_order_with_rules_is_stored_without_a_playlist_update() {
    let applied = auto_section(auto_override(&[]));
    let env = env_with_store(&applied, "old");
    let meta = FailoverGroupMeta { applied_overrides: Some(applied), ..FailoverGroupMeta::default() };
    FailoverGroupStore::write(
        &env.target_path,
        &[record(FailoverGroupOrigin::AutoEdited, "zdf", FailoverGroupPolicy::Auto)],
        &[],
        Some(FailoverGroupSideFiles { catalog: &catalog(), meta: &meta }),
    )
    .expect("store written");
    let next = AutoGroupOverrideDto { order: vec![dynamic_selector("ZDF UHD")], ..auto_override(&[]) };

    assert!(save_and_apply(&env, &entry(auto_section(next), "new")).await);

    let stored = FailoverGroupStore::load_target_data(&env.target_path, 0).expect("stored groups");
    let members: Vec<_> = stored.groups[&GROUP_VID].members.iter().map(|member| member.member_vid).collect();
    assert_eq!(members, vids(&[3, 1, 2]));
    assert_eq!(stored.meta.overrides_etag.as_deref(), Some("new"));
}
