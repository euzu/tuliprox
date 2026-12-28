use super::*;
use crate::fetched_playlist::{FetchedPlaylist, ManagedEpg};
use shared::{
    foundation::get_filter,
    model::{
        CatchupOutputAnalytics, CatchupProperties, FieldDelta, HookCtx, ItemOverride, LiveStreamProperties,
        MappingStage, NoPlugins, OverrideItemKind, PluginAbort, PluginHook, PluginHost, PluginRunReport,
        StreamProperties, TargetType,
    },
    utils::Internable,
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tuliprox_core::model::{
    CompiledMapping, CompiledMappingRule, ConfigInput, ConfigTarget, InputAliasMap, MappingProgram, OverrideKey,
    OverrideLookup, TransformStage,
};
use tuliprox_repository::MemoryPlaylistSource;

fn catchup_item(name: &str, group: &str) -> PlaylistItem {
    let live_props = LiveStreamProperties {
        catchup: Some(CatchupProperties {
            mode: Some("append".intern()),
            days: Some("7".intern()),
            ..Default::default()
        }),
        ..Default::default()
    };
    PlaylistItem {
        header: PlaylistItemHeader {
            name: name.intern(),
            title: name.intern(),
            group: group.intern(),
            url: format!("http://provider.example/{name}.ts").intern(),
            xtream_cluster: XtreamCluster::Live,
            item_type: PlaylistItemType::Live,
            additional_properties: Some(StreamProperties::Live(Box::new(live_props))),
            input_name: "test_input".intern(),
            ..Default::default()
        },
    }
}

fn plain_item(name: &str, group: &str) -> PlaylistItem {
    PlaylistItem {
        header: PlaylistItemHeader {
            name: name.intern(),
            title: name.intern(),
            group: group.intern(),
            url: format!("http://provider.example/{name}.ts").intern(),
            xtream_cluster: XtreamCluster::Live,
            item_type: PlaylistItemType::Live,
            input_name: "test_input".intern(),
            ..Default::default()
        },
    }
}

fn loss(name: &str, group: &str, stage: &str, reason: &str) -> CatchupLossRow {
    CatchupLossRow {
        name: name.to_string(),
        group: group.to_string(),
        input: "test_input".to_string(),
        stage: stage.to_string(),
        reason: reason.to_string(),
    }
}

fn dsl_mapping(id: &str, filter: &str, script: &str) -> CompiledMapping {
    CompiledMapping {
        id: id.to_string(),
        match_as_ascii: false,
        stage: MappingStage::Processing,
        rules: vec![CompiledMappingRule {
            name: None,
            filter: get_filter(filter, None).expect("filter parses"),
            program: MappingProgram::Dsl(MapperScript::parse(script, None).expect("script parses")),
        }],
        counters: vec![],
        templates: None,
    }
}

fn rhai_mapping(id: &str, filter: &str, script: &str) -> CompiledMapping {
    CompiledMapping {
        id: id.to_string(),
        match_as_ascii: false,
        stage: MappingStage::Processing,
        rules: vec![CompiledMappingRule {
            name: None,
            filter: get_filter(filter, None).expect("filter parses"),
            program: MappingProgram::Rhai(
                tuliprox_core::scripting::MappingScript::compile(script).expect("script compiles"),
            ),
        }],
        counters: vec![],
        templates: None,
    }
}

fn target_with(filter: Option<&str>, mappings: Vec<CompiledMapping>) -> ConfigTarget {
    let mut target = super::mapping_stage::build_target(mappings, false);
    target.filter.processing = filter.map(|expression| get_filter(expression, None).expect("filter parses"));
    target
}

/// Runs the async pipeline the way the pre-pipe gate of a target run
/// feeds it: input items are noted before the stages run.
async fn run_pipeline(
    items: Vec<PlaylistItem>,
    target: &ConfigTarget,
    pipe: &[TransformStage],
) -> (Vec<PlaylistGroup>, CatchupLossSummary) {
    let mut tracker = CatchupLossTracker::new();
    for item in &items {
        tracker.note_input_item(item);
    }
    let (groups, _) = execute_pipeline_on_items_with_loss_tracker(
        items,
        target,
        "test_input",
        pipe,
        &NoPlugins,
        None,
        Some(&mut tracker),
    )
    .await
    .expect("pipeline succeeds");
    (groups, tracker.summary())
}

/// Runs the full per-input pipe including the pre-pipe gate.
async fn run_pipe(
    groups: Vec<PlaylistGroup>,
    target: &ConfigTarget,
    bouquet: Option<&tuliprox_core::model::TargetBouquetFilter>,
) -> (Vec<PlaylistGroup>, CatchupLossSummary) {
    run_pipe_with(groups, target, bouquet, &NoPlugins, None).await
}

async fn run_pipe_with<P: PluginHost>(
    groups: Vec<PlaylistGroup>,
    target: &ConfigTarget,
    bouquet: Option<&tuliprox_core::model::TargetBouquetFilter>,
    plugins: &P,
    overrides: Option<&TargetOverrideSet>,
) -> (Vec<PlaylistGroup>, CatchupLossSummary) {
    let input = ConfigInput { name: "test_input".intern(), ..ConfigInput::default() };
    let source = MemoryPlaylistSource::new(groups).into_source();
    let mut fetched = FetchedPlaylist { input: &input, source, epg: None, managed_epg: ManagedEpg::default() };
    let mut duplicates = HashSet::new();
    let mut tracker = CatchupLossTracker::new();
    let pipe = target.execution_plan.transform_stages.clone();
    let (mut processed, _) = execute_pipe_with_loss_tracker(
        target,
        &pipe,
        &mut fetched,
        &mut duplicates,
        false,
        bouquet,
        plugins,
        overrides,
        &mut tracker,
    )
    .await
    .expect("pipe succeeds");
    (processed.source.take_groups(), tracker.summary())
}

fn one_group(items: Vec<PlaylistItem>) -> Vec<PlaylistGroup> {
    vec![PlaylistGroup { id: 1, title: "G1".intern(), xtream_cluster: XtreamCluster::Live, channels: items }]
}

#[tokio::test]
async fn filter_removes_catchup_channel() {
    let target = target_with(Some(r#"Name = "Kept""#), vec![]);
    let items = vec![catchup_item("Dropped", "G1"), catchup_item("Kept", "G1"), plain_item("Plain", "G1")];
    let (groups, summary) = run_pipe(one_group(items), &target, None).await;

    assert_eq!(groups.iter().map(|g| g.channels.len()).sum::<usize>(), 1);
    assert_eq!(summary.input, 2);
    assert_eq!(summary.after_filter, 1);
    assert_eq!(summary.after_mapping, 1);
    assert_eq!(summary.total, 1);
    assert_eq!(summary.truncated, 0);
    assert_eq!(summary.losses, vec![loss("Dropped", "G1", "filter", "removed_by_filter")]);
}

#[tokio::test]
async fn mapping_removes_catchup_but_keeps_the_channel() {
    let strip = dsl_mapping("strip", r#"Name = "StripMe""#, r#"@catchup = "0""#);
    let target = target_with(None, vec![strip]);
    let items = vec![catchup_item("StripMe", "G1"), catchup_item("Kept", "G1")];
    let (groups, summary) = run_pipeline(items, &target, &[TransformStage::Map]).await;

    assert_eq!(groups.iter().map(|g| g.channels.len()).sum::<usize>(), 2);
    let stripped =
        &groups[0].channels.iter().find(|item| item.header.name.as_ref() == "StripMe").expect("stripped channel stays");
    assert!(!live_item_has_catchup(stripped));
    assert_eq!(summary.input, 2);
    assert_eq!(summary.after_mapping, 1);
    assert_eq!(summary.total, 1);
    assert_eq!(summary.losses, vec![loss("StripMe", "G1", "mapping", "catchup_removed_by_mapping")]);
}

#[tokio::test]
async fn mapping_removes_the_channel() {
    let discard = rhai_mapping("discard", r#"Name = "DropMe""#, "item = 1;");
    let target = target_with(None, vec![discard]);
    let items = vec![catchup_item("DropMe", "G1"), catchup_item("Kept", "G1")];
    let (groups, summary) = run_pipeline(items, &target, &[TransformStage::Map]).await;

    assert_eq!(groups.iter().map(|g| g.channels.len()).sum::<usize>(), 1);
    assert_eq!(summary.input, 2);
    assert_eq!(summary.after_mapping, 1);
    assert_eq!(summary.total, 1);
    assert_eq!(summary.losses, vec![loss("DropMe", "G1", "mapping", "removed_by_mapping")]);
}

#[tokio::test]
async fn after_epg_mapping_removes_catchup() {
    let strip = super::mapping_stage::build_mapping("strip", MappingStage::AfterEpg, r#"@catchup = "0""#);
    let target = super::mapping_stage::build_target(vec![strip], false);
    let mut tracker = CatchupLossTracker::new();
    let item = catchup_item("StripMe", "G1");
    tracker.note_input_item(&item);
    let mut source = MemoryPlaylistSource::new(one_group(vec![item])).into_source();
    let groups =
        map_playlist_at_stage_with_loss_tracker(&mut source, &target, MappingStage::AfterEpg, None, Some(&mut tracker))
            .expect("after-epg mapping runs");

    assert_eq!(groups[0].channels.len(), 1);
    assert!(!live_item_has_catchup(&groups[0].channels[0]));
    let summary = tracker.summary();
    assert_eq!(summary.input, 1);
    assert_eq!(summary.total, 1);
    assert_eq!(summary.losses, vec![loss("StripMe", "G1", "after_epg_mapping", "catchup_removed_by_mapping")]);
}

#[tokio::test]
async fn both_processing_orders_count_at_their_real_borders() {
    let build = || {
        let strip = dsl_mapping("strip", r#"Name = "StripMe""#, r#"@catchup = "0""#);
        target_with(Some(r#"Name != "FilteredOut""#), vec![strip])
    };
    let items = || vec![catchup_item("FilteredOut", "G1"), catchup_item("StripMe", "G1"), catchup_item("Kept", "G1")];

    let target = build();
    let (_, frm) =
        run_pipeline(items(), &target, &[TransformStage::Filter, TransformStage::Rename, TransformStage::Map]).await;
    assert_eq!(frm.input, 3);
    assert_eq!(frm.after_filter, 2);
    assert_eq!(frm.after_mapping, 1);
    assert_eq!(frm.total, 2);
    assert_eq!(
        frm.losses,
        vec![
            loss("FilteredOut", "G1", "filter", "removed_by_filter"),
            loss("StripMe", "G1", "mapping", "catchup_removed_by_mapping"),
        ]
    );

    let target = build();
    let (_, mfr) =
        run_pipeline(items(), &target, &[TransformStage::Map, TransformStage::Filter, TransformStage::Rename]).await;
    assert_eq!(mfr.input, 3);
    assert_eq!(mfr.after_mapping, 2);
    assert_eq!(mfr.after_filter, 1);
    assert_eq!(mfr.total, 2);
    assert_eq!(
        mfr.losses,
        vec![
            loss("StripMe", "G1", "mapping", "catchup_removed_by_mapping"),
            loss("FilteredOut", "G1", "filter", "removed_by_filter"),
        ]
    );
}

#[tokio::test]
async fn bouquet_rejection_is_its_own_reason() {
    let target = target_with(None, vec![]);
    let bouquet_dto =
        shared::model::PlaylistClusterBouquetDto { live: Some(vec!["Kids".to_string()]), vod: None, series: None };
    let bouquet = tuliprox_core::model::TargetBouquetFilter::from_dto(
        shared::model::TargetBouquetDto::whitelist(bouquet_dto),
        Arc::default(),
    )
    .expect("bouquet parses");
    let groups = vec![
        PlaylistGroup {
            id: 1,
            title: "Kids".intern(),
            xtream_cluster: XtreamCluster::Live,
            channels: vec![catchup_item("KidChannel", "Kids")],
        },
        PlaylistGroup {
            id: 2,
            title: "Adults".intern(),
            xtream_cluster: XtreamCluster::Live,
            channels: vec![catchup_item("AdultChannel", "Adults")],
        },
    ];
    let (processed, summary) = run_pipe(groups, &target, Some(&bouquet)).await;

    assert_eq!(processed.len(), 1);
    assert_eq!(processed[0].title.as_ref(), "Kids");
    assert_eq!(summary.input, 2);
    assert_eq!(summary.after_filter, 1);
    assert_eq!(summary.total, 1);
    assert_eq!(summary.losses, vec![loss("AdultChannel", "Adults", "bouquet", "bouquet_rejected")]);
}

#[tokio::test]
async fn duplicate_removal_is_its_own_reason() {
    let dto = ConfigTargetDto {
        options: Some(ConfigTargetOptions { remove_duplicates: true, ..Default::default() }),
        ..Default::default()
    };
    let target = ConfigTarget::from(&dto);
    let mut first = catchup_item("First", "G1");
    first.header.id = "ch-1".intern();
    let mut second = catchup_item("Second", "G1");
    second.header.id = first.header.id.clone();
    second.header.url = first.header.url.clone();
    let (groups, summary) = run_pipe(one_group(vec![first, second]), &target, None).await;

    assert_eq!(groups.iter().map(|g| g.channels.len()).sum::<usize>(), 1);
    assert_eq!(summary.input, 2);
    assert_eq!(summary.total, 1);
    assert_eq!(summary.losses, vec![loss("Second", "G1", "duplicate", "duplicate")]);
}

#[tokio::test]
async fn persist_filter_removal_is_counted() {
    let mut target = target_with(None, vec![]);
    target.filter.persist = Some(get_filter(r#"Name = "Kept""#, None).expect("filter parses"));
    let mut tracker = CatchupLossTracker::new();
    let mut groups = one_group(vec![catchup_item("Dropped", "G1"), catchup_item("Kept", "G1")]);
    for item in &groups[0].channels {
        tracker.note_input_item(item);
    }
    apply_persist_filter_with_loss_tracker(&target, &mut groups, Some(&mut tracker));

    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0].channels.len(), 1);
    let summary = tracker.summary();
    assert_eq!(summary.input, 2);
    assert_eq!(summary.total, 1);
    assert_eq!(summary.losses, vec![loss("Dropped", "G1", "persist_filter", "removed_by_persist_filter")]);
}

#[test]
fn hidden_catchup_item_is_a_loss_with_its_own_reason() {
    let mut item = catchup_item("Hidden", "G1");
    item.header.uuid = UUIDType::from_valid_uuid("hidden-uuid-1");
    let mut tracker = CatchupLossTracker::new();
    tracker.begin_input(HashSet::from([item.header.uuid]));
    // Two lines of the playlist can share one uuid.
    tracker.note_input_item(&item);
    tracker.note_input_item(&item);
    assert!(!tracker.counts(&item), "a later stage must not count it again");

    let summary = tracker.summary();
    assert_eq!(summary.input, 2);
    assert_eq!(summary.after_filter, 0);
    assert_eq!(summary.total, 2);
    assert_eq!(summary.losses, vec![loss("Hidden", "G1", "hidden", "hidden_override"); 2]);
}

#[test]
fn failover_merge_shrinks_the_funnel_without_a_loss() {
    let mut tracker = CatchupLossTracker::new();
    for name in ["MemberA", "MemberB", "MemberC"] {
        tracker.note_input_item(&catchup_item(name, "G1"));
    }
    tracker.snapshot_after_mapping();
    tracker.record_failover_merge(2);

    let summary = tracker.summary();
    assert_eq!(summary.input, 3);
    assert_eq!(summary.after_mapping, 3);
    assert_eq!(summary.merged_failover, 2);
    assert_eq!(summary.total, 0);
    assert_eq!(summary.losses, Vec::<CatchupLossRow>::new());
}

#[test]
fn a_member_of_two_groups_is_merged_once() {
    let members = |uuid: u8| -> Vec<PlaylistItem> {
        (1..=3)
            .map(|index| {
                let mut item = catchup_item(&format!("Member{index}"), "G1");
                item.header.id = index.to_string().into();
                item.header.uuid = shared::model::UUIDType([uuid + index; 32]);
                item
            })
            .collect()
    };
    let group = |key: &str, members: &[PlaylistItem]| tuliprox_repository::PendingFailoverGroup {
        group_uuid: shared::model::UUIDType::default(),
        key: key.into(),
        origin: shared::model::FailoverGroupOrigin::Auto,
        policy: shared::model::FailoverGroupPolicy::default(),
        members: members.to_vec(),
        orphaned: Vec::new(),
        epg_split: false,
    };
    // Three channels leave the list, two group channels take their place.
    // The second group holds the same channels under alias uuids.
    let groups = [group("one", &members(0)), group("two", &members(100))];
    assert_eq!(super::target::merged_catchup_members(&groups), 1);
    assert_eq!(super::target::merged_catchup_members(&groups[..1]), 2);
    assert_eq!(super::target::merged_catchup_members(&[]), 0);
}

#[tokio::test]
async fn loss_list_is_capped_and_the_csv_says_so() {
    let over_cap = CATCHUP_LOSS_LIST_LIMIT + 1;
    let items: Vec<PlaylistItem> = (0..over_cap).map(|idx| catchup_item(&format!("Ch{idx}"), "G1")).collect();
    let target = target_with(Some(r#"Name = "ZZZ""#), vec![]);
    let mut tracker = CatchupLossTracker::new();
    for item in &items {
        tracker.note_input_item(item);
    }
    let (_, _) = execute_pipeline_on_items_with_loss_tracker(
        items,
        &target,
        "test_input",
        &[TransformStage::Filter],
        &NoPlugins,
        None,
        Some(&mut tracker),
    )
    .await
    .expect("pipeline succeeds");

    let summary = tracker.summary();
    assert_eq!(summary.input, over_cap);
    assert_eq!(summary.after_filter, 0);
    assert_eq!(summary.total, over_cap);
    assert_eq!(summary.truncated, 1);
    assert_eq!(summary.losses.len(), CATCHUP_LOSS_LIST_LIMIT);

    let analytics_input = TargetAnalyticsInput::new(Arc::new(SourceAnalyticsInfo::default()));
    let (_, _, _, loss_csv) = compute_target_analytics(
        "/tmp",
        &analytics_input,
        &[],
        &[],
        &[],
        Some(&CatchupLossData { summary, outputs: vec![] }),
    );
    let lines: Vec<&str> = loss_csv.lines().collect();
    assert_eq!(lines.len(), CATCHUP_LOSS_LIST_LIMIT + 2);
    assert_eq!(lines[0], "name,group,input,stage,reason");
    assert_eq!(lines[CATCHUP_LOSS_LIST_LIMIT], "Ch499,G1,test_input,filter,removed_by_filter");
    assert_eq!(lines[CATCHUP_LOSS_LIST_LIMIT + 1], ",,,list_truncated,1 more affected channels omitted");
}

#[tokio::test]
async fn target_without_catchup_stays_inactive() {
    let target = target_with(Some(r#"Name = "Kept""#), vec![]);
    let items = vec![plain_item("Dropped", "G1"), plain_item("Kept", "G1")];
    let (groups, summary) = run_pipeline(items, &target, &[TransformStage::Filter]).await;

    assert_eq!(groups.iter().map(|g| g.channels.len()).sum::<usize>(), 1);
    assert_eq!(summary.input, 0);
    assert_eq!(summary.after_filter, 0);
    assert_eq!(summary.after_mapping, 0);
    assert_eq!(summary.total, 0);
    assert_eq!(summary.losses, Vec::<CatchupLossRow>::new());
}

#[test]
fn output_status_carried_dropped_and_not_supported() {
    let mut tracker = CatchupLossTracker::new();
    let items = vec![catchup_item("Kept", "G1"), catchup_item("Other", "G1")];
    for item in &items {
        tracker.note_input_item(item);
    }
    let outputs = vec![
        CatchupOutputSpec {
            output: TargetType::M3u,
            filter: Some(get_filter(r#"Name = "Kept""#, None).expect("filter parses")),
        },
        CatchupOutputSpec { output: TargetType::Xtream, filter: None },
        CatchupOutputSpec { output: TargetType::HdHomeRun, filter: None },
        CatchupOutputSpec { output: TargetType::Strm, filter: None },
    ];
    let analytics_input = TargetAnalyticsInput::new(Arc::new(SourceAnalyticsInfo::default()));
    let watch = one_group(items);
    let (dto, ..) = compute_target_analytics(
        "/tmp",
        &analytics_input,
        &watch,
        &watch,
        &[],
        Some(&CatchupLossData { summary: tracker.summary(), outputs }),
    );
    let catchup = dto.catchup.expect("catchup analytics present");
    assert_eq!(catchup.channels, 2);
    assert_eq!(
        catchup.outputs,
        vec![
            CatchupOutputAnalytics { output: TargetType::M3u, status: "supported".to_string(), carried: 1, dropped: 1 },
            CatchupOutputAnalytics {
                output: TargetType::Xtream,
                status: "supported".to_string(),
                carried: 2,
                dropped: 0
            },
            CatchupOutputAnalytics {
                output: TargetType::HdHomeRun,
                status: "not_supported".to_string(),
                carried: 0,
                dropped: 2,
            },
            CatchupOutputAnalytics {
                output: TargetType::Strm,
                status: "not_supported".to_string(),
                carried: 0,
                dropped: 2,
            },
        ]
    );
}

#[test]
fn output_status_uses_the_view_of_its_own_output() {
    let mut tracker = CatchupLossTracker::new();
    let mut base_items = vec![catchup_item("A", "G1"), catchup_item("B", "G1")];
    base_items[0].header.chno = 1;
    base_items[1].header.chno = 2;
    for item in &base_items {
        tracker.note_input_item(item);
    }
    // The Xtream view numbers its channels differently and adds a curated channel at Chno 1.
    let mut xtream_items = vec![catchup_item("A", "G1"), catchup_item("B", "G1"), catchup_item("C", "G1")];
    xtream_items[0].header.chno = 2;
    xtream_items[1].header.chno = 3;
    xtream_items[2].header.chno = 1;
    let outputs = vec![
        CatchupOutputSpec {
            output: TargetType::M3u,
            filter: Some(get_filter("Chno = 1", None).expect("filter parses")),
        },
        CatchupOutputSpec { output: TargetType::Xtream, filter: None },
    ];
    let analytics_input = TargetAnalyticsInput::new(Arc::new(SourceAnalyticsInfo::default()));
    let base = one_group(base_items);
    let xtream = one_group(xtream_items);
    let (dto, ..) = compute_target_analytics(
        "/tmp",
        &analytics_input,
        &base,
        &xtream,
        &[],
        Some(&CatchupLossData { summary: tracker.summary(), outputs }),
    );
    let catchup = dto.catchup.expect("catchup analytics present");
    assert_eq!(
        catchup.outputs,
        vec![
            CatchupOutputAnalytics { output: TargetType::M3u, status: "supported".to_string(), carried: 1, dropped: 1 },
            CatchupOutputAnalytics {
                output: TargetType::Xtream,
                status: "supported".to_string(),
                carried: 3,
                dropped: 0
            },
        ]
    );
}

#[tokio::test]
async fn several_inputs_keep_their_own_stage_counts() {
    let strip = dsl_mapping("strip", r#"Name = "StripMe""#, r#"@catchup = "0""#);
    let target = target_with(Some(r#"Name != "FilteredOut""#), vec![strip]);
    let pipe = [TransformStage::Filter, TransformStage::Rename, TransformStage::Map];
    let mut tracker = CatchupLossTracker::new();
    for names in [["FilteredOut", "StripMe", "KeptA"], ["StripMe", "KeptB", "KeptC"]] {
        let items: Vec<PlaylistItem> = names.iter().map(|name| catchup_item(name, "G1")).collect();
        tracker.begin_input(HashSet::new());
        for item in &items {
            tracker.note_input_item(item);
        }
        execute_pipeline_on_items_with_loss_tracker(
            items,
            &target,
            "test_input",
            &pipe,
            &NoPlugins,
            None,
            Some(&mut tracker),
        )
        .await
        .expect("pipeline succeeds");
    }

    let summary = tracker.summary();
    assert_eq!(summary.input, 6);
    assert_eq!(summary.after_filter, 5);
    assert_eq!(summary.after_mapping, 3);
    assert_eq!(summary.total, 3);
}

#[tokio::test]
async fn final_deduplication_is_counted_as_duplicate() {
    let mut target = target_with(None, vec![]);
    target.execution_plan.post_merge_content_dedup = Some(shared::model::DeduplicateConfig::default());
    let items = vec![catchup_item("News HD", "G1"), catchup_item("News 4K", "G1"), catchup_item("Sport", "G1")];
    let mut tracker = CatchupLossTracker::new();
    for item in &items {
        tracker.note_input_item(item);
    }
    let mut step = StepMeasure::new("test", |_, _| {});
    let groups = prepare_eligible_catalog(
        &NoPlugins,
        &target,
        one_group(items),
        &HashSet::new(),
        &mut step,
        &mut shared::model::PluginRunReport::default(),
        Some(&mut tracker),
    )
    .await
    .expect("no plugin aborts");

    assert_eq!(groups[0].channels.len(), 2);
    let summary = tracker.summary();
    assert_eq!(summary.total, 1);
    assert_eq!(summary.losses, vec![loss("News HD", "G1", "duplicate", "duplicate")]);
}

/// Removes one channel in the given hook.
#[derive(Clone)]
struct DropHost(PluginHook);

#[allow(clippy::unused_async_trait_impl, reason = "the fixture answers at once")]
impl PluginHost for DropHost {
    fn wants(&self, hook: PluginHook, _target: &str) -> bool { hook == self.0 }

    fn on_stage(
        &self,
        _hook: PluginHook,
        _ctx: &HookCtx<'_>,
        items: &mut Vec<PlaylistItem>,
        _report: &mut PluginRunReport,
    ) -> impl std::future::Future<Output = Result<(), PluginAbort>> + Send {
        items.retain(|item| item.header.name.as_ref() != "DropMe");
        async { Ok(()) }
    }
}

#[tokio::test]
async fn channel_removed_by_a_plugin_is_counted() {
    let target = target_with(None, vec![]);
    let mut items = vec![catchup_item("DropMe", "G1"), plain_item("DropMe", "G1"), catchup_item("Kept", "G1")];
    for (index, item) in items.iter_mut().enumerate() {
        item.header.id = index.to_string().intern();
    }
    let (groups, summary) =
        run_pipe_with(one_group(items), &target, None, &DropHost(PluginHook::AfterFilter), None).await;

    assert_eq!(groups[0].channels.len(), 1);
    assert_eq!(summary.input, 2);
    assert_eq!(summary.after_filter, 1);
    assert_eq!(summary.losses, vec![loss("DropMe", "G1", "plugin", "removed_by_plugin")]);
}

#[tokio::test]
async fn channel_removed_by_a_plugin_after_mapping_lowers_the_mapping_count() {
    let mut target = target_with(None, vec![]);
    target.execution_plan.transform_stages = vec![TransformStage::Map, TransformStage::Filter, TransformStage::Rename];
    let mut items = vec![catchup_item("DropMe", "G1"), catchup_item("Kept", "G1")];
    for (index, item) in items.iter_mut().enumerate() {
        item.header.id = index.to_string().intern();
    }
    let (_, summary) = run_pipe_with(one_group(items), &target, None, &DropHost(PluginHook::AfterMap), None).await;

    assert_eq!((summary.input, summary.after_mapping, summary.after_filter), (2, 1, 1));
    assert_eq!(summary.losses, vec![loss("DropMe", "G1", "plugin", "removed_by_plugin")]);
}

fn override_set(id: &str, item_override: ItemOverride) -> TargetOverrideSet {
    let input = ConfigInput { name: "test_input".intern(), ..ConfigInput::default() };
    let key = OverrideKey::new(OverrideItemKind::Live, id);
    let lookup = OverrideLookup::new(HashMap::from([(key, Arc::new(item_override))]));
    TargetOverrideSet::new(
        HashMap::from([(Arc::from("test_input"), lookup)]),
        HashMap::new(),
        InputAliasMap::from_inputs(&[Arc::new(input)]),
        Vec::new(),
    )
}

#[tokio::test]
async fn catchup_switched_off_by_an_override_is_counted() {
    let target = target_with(None, vec![]);
    let set = override_set("1", ItemOverride { catchup: FieldDelta::Set(0), ..Default::default() });
    let mut stripped = catchup_item("Stripped", "G1");
    stripped.header.id = "1".intern();
    let mut kept = catchup_item("Kept", "G1");
    kept.header.id = "2".intern();
    let (groups, summary) = run_pipe_with(one_group(vec![stripped, kept]), &target, None, &NoPlugins, Some(&set)).await;

    assert_eq!(groups[0].channels.len(), 2);
    assert_eq!(summary.input, 2);
    assert_eq!(summary.after_filter, 1);
    assert_eq!(summary.losses, vec![loss("Stripped", "G1", "override", "catchup_removed_by_override")]);
}

#[tokio::test]
async fn hidden_channel_removed_by_the_filter_stays_a_hidden_loss() {
    let target = target_with(Some(r#"Name = "Kept""#), vec![]);
    let set = override_set("1", ItemOverride { hidden: FieldDelta::Set(true), ..Default::default() });
    let mut hidden = catchup_item("Hidden", "G1");
    hidden.header.id = "1".intern();
    let mut kept = catchup_item("Kept", "G1");
    kept.header.id = "2".intern();
    let (_, summary) = run_pipe_with(one_group(vec![hidden, kept]), &target, None, &NoPlugins, Some(&set)).await;

    assert_eq!(summary.input, 2);
    assert_eq!(summary.after_filter, 1);
    assert_eq!(summary.total, 1);
    assert_eq!(summary.losses, vec![loss("Hidden", "G1", "hidden", "hidden_override")]);
}

#[test]
fn losing_a_favourite_copy_is_no_loss() {
    let mut target = target_with(None, vec![]);
    target.filter.persist = Some(get_filter(r#"Group = "G1""#, None).expect("filter parses"));
    let mut copy = catchup_item("Channel", "Favourites");
    copy.header.uuid = UUIDType::from_valid_uuid("favourite-copy");
    let mut groups = one_group(vec![catchup_item("Channel", "G1"), copy]);
    let mut tracker = CatchupLossTracker::new();
    tracker.note_input_item(&groups[0].channels[0]);
    tracker.note_copy(groups[0].channels[1].header.uuid);
    apply_persist_filter_with_loss_tracker(&target, &mut groups, Some(&mut tracker));

    assert_eq!(groups[0].channels.len(), 1);
    assert_eq!(tracker.summary().total, 0);
}

#[test]
fn losing_a_copy_of_a_failover_group_is_no_loss() {
    let mut target = target_with(None, vec![]);
    target.filter.persist = Some(get_filter(r#"Group = "G1""#, None).expect("filter parses"));
    let group_uuid = UUIDType::from_valid_uuid("group-channel");
    let mut channel = catchup_item("Channel", "G1");
    channel.header.uuid = group_uuid;
    channel.header.failover_group_uuid = Some(group_uuid);
    let mut copy = channel.clone();
    copy.header.uuid = UUIDType::from_valid_uuid("copy-of-the-group");
    copy.header.group = "Favourites".intern();
    let mut groups = one_group(vec![channel, copy]);
    let mut tracker = CatchupLossTracker::new();
    tracker.note_input_item(&groups[0].channels[0]);
    apply_persist_filter_with_loss_tracker(&target, &mut groups, Some(&mut tracker));

    assert_eq!(groups[0].channels.len(), 1);
    assert_eq!(tracker.summary().total, 0);
}

#[tokio::test]
async fn loss_report_order_matches_below_and_above_filter_chunk_limit() {
    let target = target_with(Some(r#"Name != "DropByFilter""#), vec![]);
    let bouquet_dto =
        shared::model::PlaylistClusterBouquetDto { live: Some(vec!["G1".to_string()]), vod: None, series: None };
    let bouquet = tuliprox_core::model::TargetBouquetFilter::from_dto(
        shared::model::TargetBouquetDto::whitelist(bouquet_dto),
        Arc::default(),
    )
    .expect("bouquet parses");

    let build_groups = |total: usize| {
        let mut g1 = Vec::with_capacity(total - 1);
        g1.push(catchup_item("DropByFilter", "G1"));
        for idx in 1..(total - 1) {
            g1.push(catchup_item(&format!("Keep{idx}"), "G1"));
        }
        vec![
            PlaylistGroup { id: 1, title: "G1".intern(), xtream_cluster: XtreamCluster::Live, channels: g1 },
            PlaylistGroup {
                id: 2,
                title: "Blocked".intern(),
                xtream_cluster: XtreamCluster::Live,
                channels: vec![catchup_item("DropByBouquet", "Blocked")],
            },
        ]
    };

    let (_, under_limit) = run_pipe(build_groups(4096), &target, Some(&bouquet)).await;
    let (_, over_limit) = run_pipe(build_groups(4097), &target, Some(&bouquet)).await;

    assert_eq!(
        under_limit.losses,
        vec![
            loss("DropByBouquet", "Blocked", "bouquet", "bouquet_rejected"),
            loss("DropByFilter", "G1", "filter", "removed_by_filter"),
        ]
    );
    assert_eq!(over_limit.losses, under_limit.losses);
}
