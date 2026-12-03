#![allow(clippy::unused_async_trait_impl, reason = "the PluginHost methods are async fns without awaits in this spy")]
use super::{
    execute_pipeline_on_groups, execute_pipeline_on_items, prepare_eligible_catalog,
    target::{finalize_playlist_view, PlaylistViewKind},
};
use crate::processor::playlist::ingest::apply_playlist_loaded_hook;
use shared::{
    foundation::get_filter,
    model::{
        ConfigTargetDto, DeduplicateConfig, DeduplicateKeep, DeduplicateMatchBy, HookCtx, NoPlugins, PlaylistGroup,
        PlaylistItem, PlaylistItemHeader, PluginAbort, PluginChnoMap, PluginDuplicateGroup, PluginGroupMerge,
        PluginHook, PluginHookStats, PluginHost, PluginKeepers, PluginRef, PluginRunReport, PluginScope, PluginScopes,
        PluginSortKeys, VirtualId, XtreamCluster,
    },
    utils::Internable,
};
use std::{
    future::Future,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
};
use tuliprox_core::{
    model::{ConfigTarget, TransformStage},
    utils::StepMeasure,
};
use tuliprox_repository::MemoryPlaylistSource;

/// Renames one group in `after-filter` and counts how often it ran.
#[derive(Clone, Default)]
struct RenameGroupHost {
    calls: Arc<AtomicUsize>,
    abort: bool,
}

impl PluginHost for RenameGroupHost {
    fn wants(&self, hook: PluginHook, _target: &str) -> bool { hook == PluginHook::AfterFilter }

    fn on_stage(
        &self,
        hook: PluginHook,
        _ctx: &HookCtx<'_>,
        items: &mut Vec<PlaylistItem>,
        report: &mut PluginRunReport,
    ) -> impl Future<Output = Result<(), PluginAbort>> + Send {
        self.calls.fetch_add(1, Ordering::Relaxed);
        let abort = self.abort;
        async move {
            if abort {
                return Err(PluginAbort { plugin: "fixture".into(), hook, reason: "refused".to_string() });
            }
            let mut stats = PluginHookStats::new("fixture", hook);
            for item in items.iter_mut().filter(|item| item.header.group.as_ref() == "News") {
                item.header.group = "Renamed".intern();
                stats.modified += 1;
            }
            report.record(&stats);
            Ok(())
        }
    }
}

fn item(name: &str, group: &str) -> PlaylistItem {
    PlaylistItem {
        header: PlaylistItemHeader {
            name: name.intern(),
            group: group.intern(),
            xtream_cluster: XtreamCluster::Live,
            ..Default::default()
        },
    }
}

fn items() -> Vec<PlaylistItem> { vec![item("One", "News"), item("Two", "Sports"), item("Drop", "Sports")] }

fn filtered_target() -> ConfigTarget {
    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.filter = get_filter(r#"name ~ "One|Two""#, None).expect("filter should parse").into();
    target
}

fn group_titles(groups: &[shared::model::PlaylistGroup]) -> Vec<String> {
    let mut titles: Vec<String> = groups.iter().map(|group| group.title.to_string()).collect();
    titles.sort();
    titles
}

#[tokio::test]
async fn after_filter_hook_sees_filtered_items_and_its_group_rename_is_regrouped() {
    let host = RenameGroupHost::default();
    let pipe = [TransformStage::Filter, TransformStage::Rename, TransformStage::Map];

    let (groups, outcome) = execute_pipeline_on_items(items(), &filtered_target(), "input", &pipe, &host, None)
        .await
        .expect("hook must not abort");

    assert_eq!(host.calls.load(Ordering::Relaxed), 1, "after-filter runs once per input");
    assert_eq!(group_titles(&groups), ["Renamed", "Sports"]);
    assert_eq!(outcome.filter.as_ref().map(|filter| filter.removed), Some(1));
    let stats = &outcome.plugins.hooks;
    assert_eq!(stats.len(), 1, "one entry per (plugin, hook)");
    assert_eq!((stats[0].hook.as_str(), stats[0].modified), ("after-filter", 1));
    assert_eq!(outcome.to_stats().plugins.hooks, outcome.plugins.hooks, "the report rides PipelineStats");
}

#[tokio::test]
async fn after_filter_hook_fires_wherever_processing_order_puts_the_filter() {
    let host = RenameGroupHost::default();
    let pipe = [TransformStage::Map, TransformStage::Rename, TransformStage::Filter];

    let (groups, _) = execute_pipeline_on_items(items(), &filtered_target(), "input", &pipe, &host, None)
        .await
        .expect("hook must not abort");

    assert_eq!(host.calls.load(Ordering::Relaxed), 1);
    assert_eq!(group_titles(&groups), ["Renamed", "Sports"]);
}

#[tokio::test]
async fn no_plugins_leaves_the_pipeline_output_unchanged() {
    let pipe = [TransformStage::Filter, TransformStage::Rename, TransformStage::Map];

    let (groups, _) = execute_pipeline_on_items(items(), &filtered_target(), "input", &pipe, &NoPlugins, None)
        .await
        .expect("NoPlugins never aborts");

    assert_eq!(group_titles(&groups), ["News", "Sports"]);
}

#[tokio::test]
async fn abort_target_failure_propagates_as_an_error() {
    let host = RenameGroupHost { abort: true, ..RenameGroupHost::default() };

    let result =
        execute_pipeline_on_items(items(), &filtered_target(), "input", &[TransformStage::Filter], &host, None).await;

    let abort = result.expect_err("abort-target must stop the pipeline");
    assert_eq!(abort.hook, PluginHook::AfterFilter);
}

// ——— Stage hooks, after-sort, strategies, on-playlist-loaded ———

/// What the [`Spy`] answers. Every field is a canned decision.
#[derive(Default)]
struct Plan {
    reverse_after_sort: bool,
    after_sort: Option<Vec<usize>>,
    sort_keys: Option<PluginSortKeys>,
    chno: Option<PluginChnoMap>,
    keepers: Option<PluginKeepers>,
    merge: Option<PluginGroupMerge>,
    loaded_drop: Option<&'static str>,
    loaded_group: Option<&'static str>,
}

/// A host that wants every hook, logs each call and answers from its [`Plan`].
#[derive(Clone, Default)]
struct Spy {
    log: Arc<Mutex<Vec<String>>>,
    plan: Arc<Plan>,
}

impl Spy {
    fn new(plan: Plan) -> Self { Self { log: Arc::default(), plan: Arc::new(plan) } }

    fn record(&self, entry: impl Into<String>) { self.log.lock().unwrap().push(entry.into()); }

    fn calls(&self) -> Vec<String> { self.log.lock().unwrap().clone() }

    fn count(&self, prefix: &str) -> usize { self.calls().iter().filter(|call| call.starts_with(prefix)).count() }
}

impl PluginHost for Spy {
    fn wants(&self, _hook: PluginHook, _target: &str) -> bool { true }

    fn scope(&self, hook: PluginHook, _ctx: &HookCtx<'_>) -> Option<PluginScopes> {
        (hook == PluginHook::PlaylistLoaded)
            .then(|| PluginScopes(vec![Arc::new(PluginScope::new(&["^Scoped".to_string()], &[]).unwrap())]))
    }

    async fn on_stage(
        &self,
        hook: PluginHook,
        _ctx: &HookCtx<'_>,
        _items: &mut Vec<PlaylistItem>,
        _report: &mut PluginRunReport,
    ) -> Result<(), PluginAbort> {
        self.record(hook.as_str());
        Ok(())
    }

    async fn on_playlist_loaded(
        &self,
        ctx: &HookCtx<'_>,
        items: &mut Vec<PlaylistItem>,
        report: &mut PluginRunReport,
    ) -> Result<(), PluginAbort> {
        self.record(format!("playlist-loaded:{}:{}", ctx.input.unwrap_or_default(), items.len()));
        let mut stats = PluginHookStats::new("spy", PluginHook::PlaylistLoaded);
        if let Some(marker) = self.plan.loaded_drop {
            let before = items.len();
            items.retain(|item| !item.header.name.contains(marker));
            stats.dropped = u64::try_from(before - items.len()).unwrap();
        }
        if let Some(group) = self.plan.loaded_group {
            for item in items.iter_mut() {
                item.header.group = group.intern();
                stats.modified += 1;
            }
        }
        report.record(&stats);
        Ok(())
    }

    async fn after_sort(
        &self,
        ctx: &HookCtx<'_>,
        items: &[&PlaylistItem],
        _report: &mut PluginRunReport,
    ) -> Result<Option<Vec<usize>>, PluginAbort> {
        self.record(format!("after-sort:{}", ctx.view.unwrap_or_default()));
        Ok(self
            .plan
            .after_sort
            .clone()
            .or_else(|| self.plan.reverse_after_sort.then(|| (0..items.len()).rev().collect())))
    }

    async fn sort_keys(
        &self,
        _plugin: &str,
        _ctx: &HookCtx<'_>,
        _items: &[&PlaylistItem],
        _report: &mut PluginRunReport,
    ) -> Result<Option<PluginSortKeys>, PluginAbort> {
        self.record("sort-key");
        Ok(self.plan.sort_keys.clone())
    }

    async fn assign_chno(
        &self,
        _plugin: &str,
        _ctx: &HookCtx<'_>,
        _items: &[&PlaylistItem],
        _report: &mut PluginRunReport,
    ) -> Result<Option<PluginChnoMap>, PluginAbort> {
        self.record("assign-chno");
        Ok(self.plan.chno.clone())
    }

    async fn resolve_duplicates(
        &self,
        _plugin: &str,
        _ctx: &HookCtx<'_>,
        groups: &[PluginDuplicateGroup<'_>],
        _report: &mut PluginRunReport,
    ) -> Result<Option<PluginKeepers>, PluginAbort> {
        self.record(format!("resolve-duplicates:{}", groups.len()));
        Ok(self.plan.keepers.clone())
    }

    async fn merge_groups(
        &self,
        _plugin: &str,
        _ctx: &HookCtx<'_>,
        groups: &[String],
        _report: &mut PluginRunReport,
    ) -> Result<Option<PluginGroupMerge>, PluginAbort> {
        self.record(format!("merge-groups:{}", groups.join(",")));
        Ok(self.plan.merge.clone())
    }
}

fn plugin_ref() -> PluginRef { "plugin:probe".parse().expect("valid plugin reference") }

fn named_item(name: &str, group: &str) -> PlaylistItem {
    PlaylistItem {
        header: PlaylistItemHeader {
            name: name.intern(),
            title: name.intern(),
            group: group.intern(),
            input_stream_id: name.intern(),
            xtream_cluster: XtreamCluster::Live,
            ..Default::default()
        },
    }
}

fn view_group(id: u32, title: &str, names: &[&str]) -> PlaylistGroup {
    PlaylistGroup {
        id,
        title: title.intern(),
        channels: names.iter().map(|name| named_item(name, title)).collect(),
        xtream_cluster: XtreamCluster::Live,
    }
}

/// `A: a1 a2`, `B: b1`: three channels in two groups.
fn two_groups() -> Vec<PlaylistGroup> { vec![view_group(1, "A", &["a1", "a2"]), view_group(2, "B", &["b1"])] }

fn layout(groups: &[PlaylistGroup]) -> Vec<String> {
    groups
        .iter()
        .map(|group| {
            let names: Vec<_> = group.channels.iter().map(|channel| channel.header.name.to_string()).collect();
            format!("{}:{}", group.title, names.join(","))
        })
        .collect()
}

fn chnos(groups: &[PlaylistGroup]) -> Vec<u32> {
    groups.iter().flat_map(|group| group.channels.iter().map(|channel| channel.header.chno)).collect()
}

async fn finalize<P: PluginHost>(
    plugins: &P,
    target: &ConfigTarget,
    playlist: Vec<PlaylistGroup>,
    view: &str,
    shared_chnos: &mut Option<std::collections::HashMap<(shared::model::UUIDType, u32), u32>>,
) -> Vec<PlaylistGroup> {
    let mut step = StepMeasure::new("test", |_, _| {});
    let kind = if view == "Xtream" { PlaylistViewKind::Xtream } else { PlaylistViewKind::Base };
    finalize_playlist_view(
        plugins,
        target,
        playlist,
        &mut step,
        kind,
        shared_chnos,
        &mut PluginRunReport::default(),
        None,
    )
    .await
    .expect("no plugin aborts")
}

#[tokio::test]
async fn stage_hooks_fire_around_every_stage_in_pipe_order() {
    let host = Spy::default();
    let pipe = [TransformStage::Filter, TransformStage::Rename, TransformStage::Map];

    execute_pipeline_on_items(items(), &filtered_target(), "input", &pipe, &host, None).await.expect("no abort");

    assert_eq!(
        host.calls(),
        ["before-filter", "after-filter", "before-rename", "after-rename", "before-map", "after-map"]
    );
}

#[tokio::test]
async fn stage_hooks_follow_a_custom_processing_order() {
    let host = Spy::default();
    let pipe = [TransformStage::Map, TransformStage::Filter];

    execute_pipeline_on_items(items(), &filtered_target(), "input", &pipe, &host, None).await.expect("no abort");

    assert_eq!(host.calls(), ["before-map", "after-map", "before-filter", "after-filter"]);
}

#[tokio::test]
async fn stage_hooks_do_not_fire_for_the_series_episode_pipeline() {
    let host = Spy::default();
    let pipe = [TransformStage::Filter, TransformStage::Rename, TransformStage::Map];
    execute_pipeline_on_items(items(), &filtered_target(), "input", &pipe, &host, None).await.expect("no abort");
    assert_eq!(host.calls().len(), 6);

    // `execute_pipeline_on_groups` takes no host at all: running it must not add a call.
    let (groups, _) = execute_pipeline_on_groups(two_groups(), &filtered_target(), &pipe, None);

    assert_eq!(host.calls().len(), 6, "episodes never re-fire the stage hooks");
    assert!(groups.iter().all(|group| group.channels.is_empty() || !group.title.is_empty()));
}

#[tokio::test]
async fn after_sort_runs_once_per_view_and_applies_the_permutation() {
    let host = Spy::new(Plan { reverse_after_sort: true, ..Plan::default() });
    let target = ConfigTarget::from(&ConfigTargetDto::default());
    let baseline = finalize(&NoPlugins, &target, two_groups(), "base", &mut None).await;
    assert_eq!(layout(&baseline), ["A:a1,a2", "B:b1"]);

    let base = finalize(&host, &target, two_groups(), "base", &mut None).await;
    assert_eq!(host.count("after-sort"), 1, "one call for the base view");
    // Reversed flat order [b1, a2, a1]: channels reorder inside their group, groups by first channel.
    assert_eq!(layout(&base), ["B:b1", "A:a2,a1"]);

    finalize(&host, &target, two_groups(), "Xtream", &mut None).await;
    assert_eq!(host.calls().iter().filter(|call| call.starts_with("after-sort")).count(), 2);
    assert_eq!(host.calls(), ["after-sort:base", "after-sort:Xtream"]);
}

#[tokio::test]
async fn an_after_sort_answer_that_is_not_a_permutation_is_ignored() {
    let target = ConfigTarget::from(&ConfigTargetDto::default());
    for bad in [vec![0, 0, 1], vec![2, 1], vec![0, 1, 7]] {
        let host = Spy::new(Plan { after_sort: Some(bad), ..Plan::default() });
        let result = finalize(&host, &target, two_groups(), "base", &mut None).await;
        assert_eq!(layout(&result), ["A:a1,a2", "B:b1"]);
    }
}

#[tokio::test]
async fn sort_key_strategy_stable_sorts_channels_within_their_group() {
    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.execution_plan.plugin_strategies.sort_key = Some(plugin_ref());
    // Flat view order is [a1, a2, b1]; the plugin wants a2 before a1.
    let host = Spy::new(Plan { sort_keys: Some(vec!["2".into(), "1".into(), "1".into()]), ..Plan::default() });

    let result = finalize(&host, &target, two_groups(), "base", &mut None).await;

    assert_eq!(host.count("sort-key"), 1);
    assert_eq!(layout(&result), ["A:a2,a1", "B:b1"]);
}

#[tokio::test]
async fn sort_key_answer_of_the_wrong_length_is_ignored() {
    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.execution_plan.plugin_strategies.sort_key = Some(plugin_ref());
    let host = Spy::new(Plan { sort_keys: Some(vec!["2".into()]), ..Plan::default() });

    let result = finalize(&host, &target, two_groups(), "base", &mut None).await;

    assert_eq!(layout(&result), ["A:a1,a2", "B:b1"]);
}

#[tokio::test]
async fn chno_strategy_numbers_listed_channels_and_the_host_numbers_the_rest() {
    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.execution_plan.plugin_strategies.assign_chno = Some(plugin_ref());
    // a1 -> 500, b1 -> 7; a2 is unlisted.
    let host = Spy::new(Plan { chno: Some(vec![(0, 500), (2, 7)]), ..Plan::default() });

    let result = finalize(&host, &target, two_groups(), "base", &mut None).await;

    // The host numbers the unlisted channel from 1, skipping numbers already taken.
    assert_eq!(chnos(&result), [500, 1, 7]);
}

#[tokio::test]
async fn chno_numbers_are_computed_once_and_shared_by_both_views() {
    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.execution_plan.plugin_strategies.assign_chno = Some(plugin_ref());
    let host = Spy::new(Plan { chno: Some(vec![(0, 500), (1, 501), (2, 502)]), ..Plan::default() });
    let mut shared_chnos = None;

    let base = finalize(&host, &target, two_groups(), "base", &mut shared_chnos).await;
    let xtream = finalize(&host, &target, two_groups(), "Xtream", &mut shared_chnos).await;

    assert_eq!(host.count("assign-chno"), 1, "the plugin is asked once per target");
    assert_eq!(chnos(&base), [500, 501, 502]);
    assert_eq!(chnos(&xtream), chnos(&base), "a channel has one number in both views");
}

fn dedupe_target(keep: DeduplicateKeep) -> ConfigTarget {
    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.execution_plan.post_merge_content_dedup =
        Some(DeduplicateConfig { match_by: DeduplicateMatchBy::Name, keep, match_as_ascii: false });
    target
}

async fn dedupe_with(host: &Spy, target: &ConfigTarget) -> Vec<String> {
    // "News" and "News HD" share the normalized key `news`; "Sports" is alone.
    let playlist = vec![view_group(1, "G", &["News", "News HD", "Sports"])];
    let mut step = StepMeasure::new("test", |_, _| {});
    let catalog = prepare_eligible_catalog(
        host,
        target,
        playlist,
        &std::collections::HashSet::new(),
        &mut step,
        &mut PluginRunReport::default(),
    )
    .await
    .expect("no plugin aborts");
    layout(&catalog)
}

#[tokio::test]
async fn resolve_duplicates_strategy_decides_which_member_survives() {
    let mut target = dedupe_target(DeduplicateKeep::Plugin(plugin_ref()));
    target.execution_plan.plugin_strategies.resolve_duplicates = Some(plugin_ref());

    // The host would keep the best quality ("News HD"); the plugin keeps the first member.
    let host = Spy::new(Plan { keepers: Some(vec![vec![0]]), ..Plan::default() });
    assert_eq!(dedupe_with(&host, &target).await, ["G:News,Sports"]);
    assert_eq!(host.count("resolve-duplicates:1"), 1, "only the group of more than one member is sent");

    // An empty keeper list falls back to the host's keep.
    let host = Spy::new(Plan { keepers: Some(vec![vec![]]), ..Plan::default() });
    assert_eq!(dedupe_with(&host, &target).await, ["G:News HD,Sports"]);
}

#[tokio::test]
async fn merge_groups_strategy_renames_members_so_the_catalog_merges_them() {
    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.execution_plan.plugin_strategies.merge_groups = Some(plugin_ref());
    let host = Spy::new(Plan {
        merge: Some(vec![("Sports".to_string(), vec!["Sport".to_string(), "SPORTS HD".to_string()])]),
        ..Plan::default()
    });
    let playlist =
        vec![view_group(1, "Sport", &["s1"]), view_group(2, "News", &["n1"]), view_group(3, "SPORTS HD", &["s2"])];
    let mut step = StepMeasure::new("test", |_, _| {});

    let catalog = prepare_eligible_catalog(
        &host,
        &target,
        playlist,
        &std::collections::HashSet::new(),
        &mut step,
        &mut PluginRunReport::default(),
    )
    .await
    .expect("no plugin aborts");

    assert_eq!(host.calls(), ["merge-groups:Sport,News,SPORTS HD"]);
    assert_eq!(layout(&catalog), ["Sports:s1,s2", "News:n1"]);
    assert!(catalog[0].channels.iter().all(|channel| &*channel.header.group == "Sports"));
}

#[tokio::test]
async fn no_plugins_leaves_the_finalize_side_untouched_even_when_strategies_are_configured() {
    let mut target = dedupe_target(DeduplicateKeep::Plugin(plugin_ref()));
    let strategies = &mut target.execution_plan.plugin_strategies;
    strategies.sort_key = Some(plugin_ref());
    strategies.assign_chno = Some(plugin_ref());
    strategies.resolve_duplicates = Some(plugin_ref());
    strategies.merge_groups = Some(plugin_ref());

    let view = finalize(&NoPlugins, &target, two_groups(), "base", &mut None).await;
    assert_eq!(layout(&view), ["A:a1,a2", "B:b1"]);
    assert_eq!(chnos(&view), [1, 2, 3], "host numbering");

    let mut step = StepMeasure::new("test", |_, _| {});
    let playlist = vec![view_group(1, "G", &["News", "News HD", "Sports"])];
    let catalog = prepare_eligible_catalog(
        &NoPlugins,
        &target,
        playlist,
        &std::collections::HashSet::new(),
        &mut step,
        &mut PluginRunReport::default(),
    )
    .await
    .expect("NoPlugins never aborts");
    assert_eq!(layout(&catalog), ["G:News HD,Sports"], "the host keeps the best quality");
}

fn loaded_items() -> Vec<PlaylistGroup> {
    vec![view_group(1, "Scoped one", &["keep1", "drop1", "keep2"]), view_group(2, "Other", &["other1", "drop2"])]
}

#[tokio::test]
async fn playlist_loaded_hook_materializes_only_the_scope_and_writes_back_drops_and_edits() {
    let host = Spy::new(Plan { loaded_drop: Some("drop"), loaded_group: Some("Scoped moved"), ..Plan::default() });
    let mut report = PluginRunReport::default();
    let source = MemoryPlaylistSource::new(loaded_items()).into_source();

    let mut hooked = apply_playlist_loaded_hook(&host, "provider", source, &mut report)
        .await
        .unwrap_or_else(|(_, abort)| panic!("no abort expected: {abort}"));

    // Only the three `Scoped*` items were sent; `Other` stayed out of the hook.
    assert_eq!(host.calls(), ["playlist-loaded:provider:3"]);
    // `drop1` is gone, the survivors are edited (regrouped); `Other` keeps its own drop2.
    assert_eq!(layout(&hooked.take_groups()), ["Scoped moved:keep1,keep2", "Other:other1,drop2"]);
    assert_eq!(report.hooks.len(), 1);
    assert_eq!((report.hooks[0].dropped, report.hooks[0].modified), (1, 2));
}

#[tokio::test]
async fn playlist_loaded_hook_skips_a_source_nothing_in_scope_matches() {
    let host = Spy::new(Plan { loaded_drop: Some("drop"), ..Plan::default() });
    let source = MemoryPlaylistSource::new(vec![view_group(1, "Other", &["x", "drop"])]).into_source();

    let mut hooked = apply_playlist_loaded_hook(&host, "provider", source, &mut PluginRunReport::default())
        .await
        .unwrap_or_else(|(_, abort)| panic!("no abort expected: {abort}"));

    assert!(host.calls().is_empty(), "no instance is spent on an input the scope never matches");
    assert_eq!(layout(&hooked.take_groups()), ["Other:x,drop"]);
}

#[tokio::test]
async fn playlist_loaded_hook_is_a_no_op_without_plugins() {
    let source = MemoryPlaylistSource::new(loaded_items()).into_source();

    let mut hooked = apply_playlist_loaded_hook(&NoPlugins, "provider", source, &mut PluginRunReport::default())
        .await
        .unwrap_or_else(|(_, abort)| panic!("no abort expected: {abort}"));

    assert_eq!(layout(&hooked.take_groups()), ["Scoped one:keep1,drop1,keep2", "Other:other1,drop2"]);
}

#[tokio::test]
async fn playlist_loaded_hook_realigns_duplicate_or_empty_ids_without_shifting_slots() {
    let host = Spy::new(Plan { loaded_drop: Some("drop"), ..Plan::default() });
    let mut item1 = named_item("drop1", "Scoped A");
    item1.header.input_stream_id = "".intern();
    item1.header.virtual_id = VirtualId::default();

    let mut item2 = named_item("other2", "Other A");
    item2.header.input_stream_id = "".intern();
    item2.header.virtual_id = VirtualId::default();

    let mut item3 = named_item("keep3", "Scoped B");
    item3.header.input_stream_id = "".intern();
    item3.header.virtual_id = VirtualId::default();

    let source = MemoryPlaylistSource::new(vec![
        PlaylistGroup {
            id: 1,
            title: "Scoped A".intern(),
            channels: vec![item1, item2],
            xtream_cluster: XtreamCluster::Live,
        },
        PlaylistGroup { id: 2, title: "Scoped B".intern(), channels: vec![item3], xtream_cluster: XtreamCluster::Live },
    ])
    .into_source();

    let mut hooked = apply_playlist_loaded_hook(&host, "provider", source, &mut PluginRunReport::default())
        .await
        .unwrap_or_else(|(_, abort)| panic!("no abort expected: {abort}"));

    assert_eq!(layout(&hooked.take_groups()), ["Other A:other2", "Scoped B:keep3"]);
}

#[derive(Clone, Default)]
struct FilterSpy;

impl PluginHost for FilterSpy {
    fn eval_filter_batch(
        &self,
        _plugin: &str,
        _func: &str,
        _args: &[String],
        _ctx: &HookCtx<'_>,
        items: &[&PlaylistItem],
        report: &mut PluginRunReport,
    ) -> impl Future<Output = Vec<bool>> + Send {
        let mut stats = PluginHookStats::new("test-filter-plugin", PluginHook::FilterEval);
        stats.kept = items.len() as u64;
        report.record(&stats);
        let decisions = vec![true; items.len()];
        async move { decisions }
    }
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn series_episode_pipeline_merges_filter_eval_report_into_caller_report() {
    use crate::{
        fetched_playlist::FetchedPlaylist,
        processor::{
            playlist::{ingest::PlaylistProcessingContext, PlaylistUpdateRunOrder, ProcessingPipe},
            stalker_refresh::StalkerRefreshMode,
            xtream_series::playlist_resolve_series,
        },
    };
    use arc_swap::{ArcSwap, ArcSwapOption};
    use shared::{
        foundation::get_target_processing_filter,
        model::{
            ConfigPaths, PlaylistItemType, SeriesStreamDetailEpisodeProperties, SeriesStreamDetailProperties,
            SeriesStreamProperties, StreamProperties,
        },
    };
    use tuliprox_core::{
        model::{AppConfig, Config, ConfigInput, ProcessTargets, SourcesConfig},
        utils::FileLockManager,
    };

    let host = FilterSpy;
    let filter = get_target_processing_filter("plugin.test-filter-plugin.keep()", None).unwrap();
    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.filter.processing = Some(filter);

    let episodes = vec![SeriesStreamDetailEpisodeProperties { id: 101, ..Default::default() }];
    let series_props = SeriesStreamProperties {
        series_id: 100,
        details: Some(SeriesStreamDetailProperties::new(None, Vec::new(), Some(episodes))),
        ..Default::default()
    };
    let item = PlaylistItem {
        header: PlaylistItemHeader {
            id: "100".intern(),
            name: "Show 1".intern(),
            title: "Show 1".intern(),
            group: "Shows".intern(),
            item_type: PlaylistItemType::SeriesInfo,
            xtream_cluster: XtreamCluster::Series,
            additional_properties: Some(StreamProperties::Series(Box::new(series_props))),
            ..Default::default()
        },
    };
    let group =
        PlaylistGroup { id: 1, title: "Shows".intern(), channels: vec![item], xtream_cluster: XtreamCluster::Series };

    let dir = tempfile::tempdir().unwrap();
    let config = Config { storage_dir: dir.path().to_string_lossy().to_string(), ..Config::default() };
    let app_config = AppConfig {
        config: Arc::new(ArcSwap::from_pointee(config)),
        sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
        hdhomerun: Arc::new(ArcSwapOption::default()),
        plugins: Arc::default(),
        api_proxy: Arc::new(ArcSwapOption::default()),
        file_locks: Arc::new(FileLockManager::default()),
        failover: Arc::default(),
        paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
            home_path: String::new(),
            config_path: String::new(),
            storage_path: String::new(),
            config_file_path: String::new(),
            sources_file_path: String::new(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: String::new(),
            custom_stream_response_path: None,
        })),
        custom_stream_response: Arc::new(ArcSwapOption::default()),
        access_token_secret: [0; 32],
        encrypt_secret: [0; 16],
        media_tools: Arc::new(tuliprox_core::model::MediaToolCapabilities::new()),
    };

    let ctx: PlaylistProcessingContext<shared::model::NoopSink, crate::metadata_sink::NoopMetadataSink, _> =
        PlaylistProcessingContext {
            client: reqwest::Client::new(),
            run_id: "test-series-report".into(),
            execution_order: PlaylistUpdateRunOrder::from(1),
            config: Arc::new(app_config),
            user_targets: Arc::new(ProcessTargets {
                enabled: false,
                inputs: Vec::new(),
                targets: Vec::new(),
                target_names: Vec::new(),
            }),
            events: shared::model::NoopSink,
            playlist_state: None,
            disabled_headers: None,
            processed_inputs: Arc::default(),
            input_completions: Arc::default(),
            input_locks: Arc::default(),
            epg_downloads: Arc::default(),
            epg_refresh_policy: shared::model::InputRefreshPolicy::NORMAL,
            provider_manager: None,
            metadata_manager: None,
            pre_processed_inputs: None,
            stalker_refresh_mode: StalkerRefreshMode::Complete,
            partial_refresh: Arc::default(),
            had_quality_rejections: Arc::default(),
            replace_target_contents: false,
            publication_deadline: None,
            input_refresh: None,
            library_update_mode: crate::processor::playlist::LibraryUpdateMode::default(),
            maintenance: None,
            override_status: None,
            plugins: host,
            imdb: crate::imdb::ImdbRatingRuntime::default(),
        };

    let input = ConfigInput { name: "test-input".intern(), ..ConfigInput::default() };
    let mut provider_fpl = FetchedPlaylist {
        input: &input,
        source: MemoryPlaylistSource::new(vec![group.clone()]).into_source(),
        epg: None,
        managed_epg: crate::fetched_playlist::ManagedEpg::default(),
    };
    let mut processed_fpl = FetchedPlaylist {
        input: &input,
        source: MemoryPlaylistSource::new(vec![group]).into_source(),
        epg: None,
        managed_epg: crate::fetched_playlist::ManagedEpg::default(),
    };

    let mut errors = Vec::new();
    let pipe: ProcessingPipe = vec![TransformStage::Filter];
    let report =
        playlist_resolve_series(&ctx, &target, &mut errors, &pipe, &mut provider_fpl, &mut processed_fpl).await;

    assert!(!report.hooks.is_empty(), "series episode plugin report must be merged into target's report");
    assert_eq!(report.hooks[0].plugin, "test-filter-plugin");
    assert_eq!(report.hooks[0].hook, PluginHook::FilterEval.as_str());
    assert_eq!(report.hooks[0].kept, 1);
}

#[derive(Clone, Default)]
struct ManagedHost {
    calls: Arc<AtomicUsize>,
}
impl PluginHost for ManagedHost {
    async fn managed_channels(
        &self,
        _plugin: &str,
        request: &shared::model::ManagedChannelRequest<'_>,
        _report: &mut PluginRunReport,
    ) -> Result<shared::model::ManagedChannelsOutput, PluginAbort> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        assert_eq!(request.destination, shared::model::ManagedDestination::Target);
        assert_eq!(request.name, "Sports target");
        assert_eq!(request.stage, Some(shared::model::ManagedChannelStage::AfterFilter));
        Ok(shared::model::ManagedChannelsOutput {
            items: request
                .inputs
                .iter()
                .map(|input| {
                    let mut value = item("Injected", "News");
                    value.header.input_name = input.intern();
                    value.header.id = format!("plugin:{input}").intern();
                    value
                })
                .collect(),
            ..Default::default()
        })
    }
}

#[tokio::test]
async fn managed_target_binding_runs_once_and_retains_each_source_input() {
    use super::super::{
        target::reconcile_target_managed,
        transform::{execute_pipe_with_insertions, ManagedStageItems},
    };
    use tuliprox_core::model::ConfigInput;
    let host = ManagedHost::default();
    let a = ConfigInput { name: "provider-a".intern(), ..Default::default() };
    let b = ConfigInput { name: "provider-b".intern(), ..Default::default() };
    let mut target = filtered_target();
    target.name = "Sports target".into();
    target.managed_channels = vec![shared::model::ManagedChannelBinding {
        plugin: PluginRef::new("bridge").unwrap(),
        stage: shared::model::ManagedChannelStage::default(),
    }];
    let mut prepared =
        reconcile_target_managed(&host, &target, &[&a, &b], None, &mut PluginRunReport::default()).await.unwrap();
    assert_eq!(host.calls.load(Ordering::Relaxed), 1);
    for input in [&a, &b] {
        let mut provider = item("One", "News");
        provider.header.input_name = Arc::clone(&input.name);
        let source = MemoryPlaylistSource::new(vec![PlaylistGroup {
            id: 1,
            title: "News".intern(),
            xtream_cluster: XtreamCluster::Live,
            channels: vec![provider],
        }])
        .into_source();
        let mut fpl = crate::fetched_playlist::FetchedPlaylist {
            input,
            source,
            epg: None,
            managed_epg: crate::fetched_playlist::ManagedEpg::default(),
        };
        let staged = prepared.remove(&input.name).unwrap();
        assert!(staged.before.is_empty());
        assert_eq!(staged.after.len(), 1);
        let (mut result, _) = execute_pipe_with_insertions(
            &target,
            &vec![TransformStage::Filter],
            &mut fpl,
            &mut std::collections::HashSet::default(),
            false,
            None,
            &host,
            None,
            staged,
            &crate::imdb::ImdbRatingRuntime::default(),
        )
        .await
        .unwrap();
        assert_eq!(result.get_channel_count(), 2);
        assert!(result.items().all(|item| item.header.input_name == input.name));
    }
    assert!(prepared.is_empty());
    let mut other = ConfigTarget::from(&ConfigTargetDto::default());
    other.name = "Other target".into();
    assert!(reconcile_target_managed(&host, &other, &[&a, &b], None, &mut PluginRunReport::default())
        .await
        .unwrap()
        .is_empty());
    assert_eq!(host.calls.load(Ordering::Relaxed), 1, "unbound target must not call or receive the plugin");
    assert!(ManagedStageItems::default().is_empty());
}

#[tokio::test]
async fn managed_insertion_respects_filter_position_and_later_rename_stages() {
    use super::super::transform::{execute_pipe_with_insertions, ManagedStageItems};
    use shared::model::{ConfigRenameDto, ItemField};
    let input = tuliprox_core::model::ConfigInput { name: "input".intern(), ..Default::default() };
    let mut target = filtered_target();
    target.rename = Some(vec![tuliprox_core::model::ConfigRename::from(&ConfigRenameDto {
        field: ItemField::Name,
        pattern: "Injected".into(),
        new_name: "Renamed managed".into(),
        t_pattern: Some("Injected".into()),
    })]);
    for after in [false, true] {
        let mut injection = item("Injected", "News");
        injection.header.input_name = Arc::clone(&input.name);
        let staged = if after {
            ManagedStageItems { after: vec![injection], ..Default::default() }
        } else {
            ManagedStageItems { before: vec![injection], ..Default::default() }
        };
        let mut fpl = crate::fetched_playlist::FetchedPlaylist {
            input: &input,
            source: MemoryPlaylistSource::new(vec![PlaylistGroup {
                id: 1,
                title: "News".intern(),
                xtream_cluster: XtreamCluster::Live,
                channels: items(),
            }])
            .into_source(),
            epg: None,
            managed_epg: crate::fetched_playlist::ManagedEpg::default(),
        };
        let (mut result, _) = execute_pipe_with_insertions(
            &target,
            &vec![TransformStage::Filter, TransformStage::Rename, TransformStage::Map],
            &mut fpl,
            &mut std::collections::HashSet::default(),
            false,
            None,
            &NoPlugins,
            None,
            staged,
            &crate::imdb::ImdbRatingRuntime::default(),
        )
        .await
        .unwrap();
        let names = result.items().map(|item| item.header.name.to_string()).collect::<Vec<_>>();
        assert_eq!(names.iter().any(|i: &String| i == "Renamed managed"), after);
        assert!(!names.iter().any(|i: &String| i == "Injected"));
        assert!(!names.iter().any(|i: &String| i == "Drop"));
        assert_eq!(names.len(), if after { 3 } else { 2 });
    }
}

fn managed_epg_test_ctx<P: PluginHost>(
    storage_dir: &std::path::Path,
    plugins: P,
) -> super::super::PlaylistProcessingContext<shared::model::NoopSink, crate::metadata_sink::NoopMetadataSink, P> {
    use arc_swap::{ArcSwap, ArcSwapOption};
    use shared::model::{ConfigPaths, PlaylistUpdateRunOrder};
    use tuliprox_core::{
        model::{AppConfig, Config, MediaToolCapabilities, ProcessTargets, SourcesConfig},
        utils::FileLockManager,
    };

    let config = Config { storage_dir: storage_dir.to_string_lossy().to_string(), ..Config::default() };
    let app_config = AppConfig {
        config: Arc::new(ArcSwap::from_pointee(config)),
        sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
        hdhomerun: Arc::new(ArcSwapOption::default()),
        plugins: Arc::default(),
        api_proxy: Arc::new(ArcSwapOption::default()),
        file_locks: Arc::new(FileLockManager::default()),
        failover: Arc::default(),
        paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
            home_path: String::new(),
            config_path: String::new(),
            storage_path: String::new(),
            config_file_path: String::new(),
            sources_file_path: String::new(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: String::new(),
            custom_stream_response_path: None,
        })),
        custom_stream_response: Arc::new(ArcSwapOption::default()),
        access_token_secret: [0; 32],
        encrypt_secret: [0; 16],
        media_tools: Arc::new(MediaToolCapabilities::new()),
    };

    super::super::PlaylistProcessingContext {
        client: reqwest::Client::new(),
        run_id: "test-managed-epg".into(),
        execution_order: PlaylistUpdateRunOrder::from(1),
        config: Arc::new(app_config),
        user_targets: Arc::new(ProcessTargets {
            enabled: false,
            inputs: Vec::new(),
            targets: Vec::new(),
            target_names: Vec::new(),
        }),
        events: shared::model::NoopSink,
        playlist_state: None,
        disabled_headers: None,
        processed_inputs: Arc::default(),
        input_completions: Arc::default(),
        input_locks: Arc::default(),
        epg_downloads: Arc::default(),
        epg_refresh_policy: shared::model::InputRefreshPolicy::NORMAL,
        provider_manager: None,
        metadata_manager: None,
        pre_processed_inputs: None,
        stalker_refresh_mode: crate::processor::StalkerRefreshMode::Complete,
        partial_refresh: Arc::default(),
        had_quality_rejections: Arc::default(),
        replace_target_contents: false,
        publication_deadline: None,
        input_refresh: None,
        library_update_mode: super::super::LibraryUpdateMode::default(),
        maintenance: None,
        override_status: None,
        plugins,
        imdb: crate::imdb::ImdbRatingRuntime::default(),
    }
}

#[derive(Clone)]
struct ScriptedManagedEpgHost {
    output: shared::model::ManagedChannelsOutput,
    match_calls: Arc<Mutex<Vec<String>>>,
    match_answer: Option<String>,
}

impl ScriptedManagedEpgHost {
    fn new(output: shared::model::ManagedChannelsOutput) -> Self {
        Self { output, match_calls: Arc::default(), match_answer: None }
    }
}

impl PluginHost for ScriptedManagedEpgHost {
    fn wants(&self, hook: PluginHook, _target: &str) -> bool {
        hook == PluginHook::MatchChannel && self.match_answer.is_some()
    }

    async fn managed_channels(
        &self,
        _plugin: &str,
        _request: &shared::model::ManagedChannelRequest<'_>,
        _report: &mut PluginRunReport,
    ) -> Result<shared::model::ManagedChannelsOutput, PluginAbort> {
        Ok(self.output.clone())
    }

    async fn match_channels(
        &self,
        _ctx: &HookCtx<'_>,
        requests: &[shared::model::PluginMatchRequest<'_>],
        _report: &mut PluginRunReport,
    ) -> Vec<Option<String>> {
        let mut calls = self.match_calls.lock().unwrap();
        for req in requests {
            calls.push(req.item.header.name.to_string());
        }
        vec![self.match_answer.clone(); requests.len()]
    }
}

fn live_channel(name: &str, input_name: &str, epg_id: Option<&str>) -> PlaylistItem {
    PlaylistItem {
        header: PlaylistItemHeader {
            id: name.intern(),
            input_stream_id: name.intern(),
            input_name: input_name.intern(),
            name: name.intern(),
            title: name.intern(),
            group: "Sports".intern(),
            url: format!("https://stream.test/{name}.ts").intern(),
            epg_channel_id: epg_id.map(Internable::intern),
            item_type: shared::model::PlaylistItemType::Live,
            xtream_cluster: XtreamCluster::Live,
            ..Default::default()
        },
    }
}

fn managed_item(id: &str, name: &str, input_name: &str, epg_id: Option<&str>, logo: &str) -> PlaylistItem {
    let mut item = live_channel(name, input_name, epg_id);
    item.header.id = format!("plugin:{id}").intern();
    item.header.input_stream_id = item.header.id.clone();
    item.header.logo = logo.intern();
    item
}

fn programme(channel: &str, start: i64, stop: i64, title: &str) -> shared::model::EpgProgramme {
    shared::model::EpgProgramme::new_all(start, stop, channel.intern(), Some(title.intern()), None, None)
}

fn finalize_target_epg(prepared: &mut super::super::target::PreparedTarget) -> Option<tuliprox_core::model::Epg> {
    let mut epg = std::mem::take(&mut prepared.epg);
    crate::processor::epg::retain_epg_referenced_by_groups(&prepared.playlist, &mut epg);
    crate::parser::xmltv::flatten_tvguide(epg, None)
}

fn xmltv_guide(
    dir: &std::path::Path,
    filename: &str,
    xml: &str,
) -> (tuliprox_core::model::EpgConfig, crate::parser::xmltv::TVGuide) {
    let path = dir.join(filename);
    std::fs::write(&path, xml).expect("write xmltv fixture");
    let epg_cfg = tuliprox_core::model::EpgConfig {
        configured_sources: None,
        configured_auto: None,
        linked_shared_sources: Vec::new(),
        sources: vec![],
        smart_match: None,
    };
    let guide = crate::parser::xmltv::TVGuide::new(vec![tuliprox_core::model::PersistedEpgSource {
        file_path: path,
        priority: 0,
        logo_override: false,
        kind: tuliprox_core::model::PersistedEpgSourceKind::Xmltv,
        source_idx: 0,
        ..tuliprox_core::model::PersistedEpgSource::default()
    }]);
    (epg_cfg, guide)
}

#[tokio::test]
async fn managed_target_binding_injects_programmes_without_input_epg_config() {
    use shared::model::{ClusterFlags, ConfigTargetOptions, EpgOutputOptions};
    use std::collections::HashMap;
    use tuliprox_core::model::ConfigInput;

    let dir = tempfile::tempdir().unwrap();
    let mut item_m = managed_item("m1", "Match One", "provider", Some("match.one"), "https://img/match1.png");
    item_m.header.epg_channel_id = Some("match.one".intern());
    let host = ScriptedManagedEpgHost::new(shared::model::ManagedChannelsOutput {
        items: vec![item_m],
        programmes: vec![
            programme("match.one", 1_700_000_000, 1_700_003_600, "Pregame"),
            programme("match.one", 1_700_003_600, 1_700_010_800, "Kickoff"),
        ],
        guide_channels: vec![],
    });
    let ctx = managed_epg_test_ctx(dir.path(), host);
    let input = ConfigInput { name: "provider".intern(), ..ConfigInput::default() };
    let provider = live_channel("Provider One", "provider", None);
    let mut playlists = vec![crate::fetched_playlist::FetchedPlaylist {
        input: &input,
        source: MemoryPlaylistSource::new(vec![PlaylistGroup {
            id: 1,
            title: "Sports".intern(),
            xtream_cluster: XtreamCluster::Live,
            channels: vec![provider],
        }])
        .into_source(),
        epg: None,
        managed_epg: crate::fetched_playlist::ManagedEpg::default(),
    }];
    let mut target = ConfigTarget::from(&ConfigTargetDto {
        options: Some(ConfigTargetOptions {
            epg_output: EpgOutputOptions { clear_invalid_ids: true, ..Default::default() },
            ..Default::default()
        }),
        ..Default::default()
    });
    target.name = "TargetNoEpg".into();
    target.managed_channels = vec![shared::model::ManagedChannelBinding {
        plugin: PluginRef::new("bridge").unwrap(),
        stage: shared::model::ManagedChannelStage::AfterFilter,
    }];

    let mut stats = HashMap::new();
    let mut errors = Vec::new();
    let mut prepared = super::super::target::prepare_playlist_for_target(
        &ctx,
        &mut playlists,
        &target,
        &mut stats,
        &mut errors,
        ClusterFlags::empty(),
        false,
        &HashMap::new(),
        &Arc::default(),
        &Arc::default(),
    )
    .await
    .expect("target preparation");

    assert!(errors.is_empty());
    let managed_out = prepared
        .playlist
        .iter()
        .flat_map(|g| &g.channels)
        .find(|c| c.header.id.as_ref() == "plugin:m1")
        .expect("managed channel present");
    assert_eq!(managed_out.header.epg_channel_id.as_deref(), Some("match.one"));

    let merged = finalize_target_epg(&mut prepared).expect("target EPG produced");
    let ch = merged.children.iter().find(|c| c.id.as_ref() == "match.one").expect("managed epg channel");
    assert_eq!(ch.title.as_deref(), Some("Match One"));
    assert_eq!(ch.icon.as_deref(), Some("https://img/match1.png"));
    let progs: Vec<_> = ch.programmes.iter().map(|p| (p.title.as_deref(), p.start, p.stop)).collect();
    assert_eq!(
        progs,
        vec![(Some("Pregame"), 1_700_000_000, 1_700_003_600), (Some("Kickoff"), 1_700_003_600, 1_700_010_800),]
    );
}

#[tokio::test]
async fn managed_input_binding_with_cached_input_carries_programmes_to_all_targets() {
    use super::super::apply_managed_channels;
    use shared::model::{ClusterFlags, PluginEpgChannel};
    use std::collections::HashMap;
    use tuliprox_core::model::ConfigInput;

    let dir = tempfile::tempdir().unwrap();
    let host = ScriptedManagedEpgHost::new(shared::model::ManagedChannelsOutput {
        items: vec![managed_item("i1", "Input Match", "provider", Some("input.match"), "https://img/in.png")],
        programmes: vec![
            programme("input.match", 100, 200, "Input Event"),
            programme("guide.team", 300, 400, "Team Schedule"),
        ],
        guide_channels: vec![PluginEpgChannel {
            id: "guide.team".into(),
            names: vec!["Team Guide".into()],
            icon: Some("https://img/team.png".into()),
        }],
    });
    let input = ConfigInput { name: "provider".intern(), ..ConfigInput::default() };
    let cached_source = MemoryPlaylistSource::new(vec![PlaylistGroup {
        id: 1,
        title: "Sports".intern(),
        xtream_cluster: XtreamCluster::Live,
        channels: vec![live_channel("Provider Team", "provider", Some("guide.team"))],
    }])
    .into_source();

    let (overlaid, managed_epg) = apply_managed_channels(
        &host,
        &input.name,
        &[PluginRef::new("bridge").unwrap()],
        cached_source.clone_source().unwrap(),
        &mut PluginRunReport::default(),
    )
    .await
    .ok()
    .expect("input overlay succeeds");
    assert!(managed_epg.is_some());

    let ctx = managed_epg_test_ctx(dir.path(), shared::model::NoPlugins);
    let mut playlists = vec![crate::fetched_playlist::FetchedPlaylist {
        input: &input,
        source: overlaid,
        epg: None,
        managed_epg: crate::fetched_playlist::ManagedEpg {
            input: managed_epg,
            ..crate::fetched_playlist::ManagedEpg::default()
        },
    }];
    let target_a = ConfigTarget::from(&ConfigTargetDto { name: "TargetA".into(), ..Default::default() });
    let target_b = ConfigTarget::from(&ConfigTargetDto { name: "TargetB".into(), ..Default::default() });

    for (target, consume) in [(&target_a, false), (&target_b, true)] {
        let mut stats = HashMap::new();
        let mut errors = Vec::new();
        let mut prepared = super::super::target::prepare_playlist_for_target(
            &ctx,
            &mut playlists,
            target,
            &mut stats,
            &mut errors,
            ClusterFlags::empty(),
            consume,
            &HashMap::new(),
            &Arc::default(),
            &Arc::default(),
        )
        .await
        .expect("target preparation");
        assert!(errors.is_empty());
        let merged = finalize_target_epg(&mut prepared).expect("EPG present for target");
        let match_ch = merged.children.iter().find(|c| c.id.as_ref() == "input.match").expect("input.match");
        assert_eq!(match_ch.programmes.len(), 1);
        assert_eq!(match_ch.programmes[0].title.as_deref(), Some("Input Event"));
        assert_eq!((match_ch.programmes[0].start, match_ch.programmes[0].stop), (100, 200));

        let guide_ch = merged.children.iter().find(|c| c.id.as_ref() == "guide.team").expect("guide.team");
        assert_eq!(guide_ch.title.as_deref(), Some("Team Guide"));
        assert_eq!(guide_ch.icon.as_deref(), Some("https://img/team.png"));
        assert_eq!(guide_ch.programmes.len(), 1);
        assert_eq!(guide_ch.programmes[0].title.as_deref(), Some("Team Schedule"));
    }
}

#[tokio::test]
async fn managed_epg_real_xmltv_source_wins_on_id_conflict() {
    use shared::model::ClusterFlags;
    use std::collections::HashMap;
    use tuliprox_core::model::ConfigInput;

    let dir = tempfile::tempdir().unwrap();
    let (epg_cfg, guide) = xmltv_guide(
        dir.path(),
        "real.xml",
        r#"<tv>
  <channel id="shared.id"><display-name>Real Channel</display-name></channel>
  <programme start="20261129120000 +0000" stop="20261129130000 +0000" channel="shared.id">
    <title>Real Programme</title>
  </programme>
</tv>"#,
    );
    let host = ScriptedManagedEpgHost::new(shared::model::ManagedChannelsOutput {
        items: vec![
            managed_item("m1", "Shared Channel", "provider", Some("SHARED.ID"), ""),
            managed_item("m2", "Plugin Only", "provider", Some("plugin.only"), ""),
        ],
        programmes: vec![
            programme("SHARED.ID", 3_000, 4_000, "Plugin Conflict Programme"),
            programme("plugin.only", 5_000, 6_000, "Plugin Only Programme"),
        ],
        guide_channels: vec![],
    });
    let ctx = managed_epg_test_ctx(dir.path(), host);
    let input = ConfigInput { name: "provider".intern(), epg: Some(epg_cfg), ..ConfigInput::default() };
    let mut playlists = vec![crate::fetched_playlist::FetchedPlaylist {
        input: &input,
        source: MemoryPlaylistSource::new(vec![PlaylistGroup {
            id: 1,
            title: "Sports".intern(),
            xtream_cluster: XtreamCluster::Live,
            channels: vec![live_channel("Provider", "provider", None)],
        }])
        .into_source(),
        epg: Some(guide),
        managed_epg: crate::fetched_playlist::ManagedEpg::default(),
    }];
    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.managed_channels = vec![shared::model::ManagedChannelBinding {
        plugin: PluginRef::new("bridge").unwrap(),
        stage: shared::model::ManagedChannelStage::AfterFilter,
    }];

    let mut stats = HashMap::new();
    let mut errors = Vec::new();
    let mut prepared = super::super::target::prepare_playlist_for_target(
        &ctx,
        &mut playlists,
        &target,
        &mut stats,
        &mut errors,
        ClusterFlags::empty(),
        false,
        &HashMap::new(),
        &Arc::default(),
        &Arc::default(),
    )
    .await
    .expect("target preparation");

    let merged = finalize_target_epg(&mut prepared).expect("EPG produced");
    let shared_ch =
        merged.children.iter().find(|c| c.id.eq_ignore_ascii_case("shared.id")).expect("shared channel present");
    assert_eq!(shared_ch.programmes.len(), 1);
    assert_eq!(shared_ch.programmes[0].title.as_deref(), Some("Real Programme"));

    let plugin_ch = merged.children.iter().find(|c| c.id.as_ref() == "plugin.only").expect("plugin.only present");
    assert_eq!(plugin_ch.programmes.len(), 1);
    assert_eq!(plugin_ch.programmes[0].title.as_deref(), Some("Plugin Only Programme"));
}

#[tokio::test]
async fn managed_guide_channels_kept_only_when_referenced_and_placed_on_first_managed_input() {
    use super::super::target::reconcile_target_managed;
    use shared::model::{ClusterFlags, PluginEpgChannel};
    use std::collections::HashMap;
    use tuliprox_core::model::ConfigInput;

    let dir = tempfile::tempdir().unwrap();
    let host = ScriptedManagedEpgHost::new(shared::model::ManagedChannelsOutput {
        items: vec![managed_item("m1", "Match B", "input-b", Some("b.item"), "")],
        programmes: vec![
            programme("b.item", 100, 200, "Item B Game"),
            programme("team.ref", 300, 400, "Referenced Guide Show"),
            programme("team.unref", 500, 600, "Unreferenced Guide Show"),
        ],
        guide_channels: vec![
            PluginEpgChannel {
                id: "team.ref".into(),
                names: vec!["Arsenal TV".into()],
                icon: Some("https://img/arsenal.png".into()),
            },
            PluginEpgChannel { id: "team.unref".into(), names: vec!["Unused TV".into()], icon: None },
        ],
    });
    let input_a = ConfigInput { name: "input-a".intern(), ..ConfigInput::default() };
    let input_b = ConfigInput { name: "input-b".intern(), ..ConfigInput::default() };
    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.managed_channels = vec![shared::model::ManagedChannelBinding {
        plugin: PluginRef::new("bridge").unwrap(),
        stage: shared::model::ManagedChannelStage::AfterFilter,
    }];

    // Placement check: guide channels go to input-b (first input with managed data), not input-a.
    let buckets =
        reconcile_target_managed(&host, &target, &[&input_a, &input_b], None, &mut PluginRunReport::default())
            .await
            .unwrap();
    assert!(!buckets.contains_key(&input_a.name));
    assert_eq!(buckets[&input_b.name].epg.len(), 3);

    let ctx = managed_epg_test_ctx(dir.path(), host);
    let mut playlists = vec![
        crate::fetched_playlist::FetchedPlaylist {
            input: &input_a,
            source: MemoryPlaylistSource::new(vec![PlaylistGroup {
                id: 1,
                title: "Sports".intern(),
                xtream_cluster: XtreamCluster::Live,
                channels: vec![live_channel("Arsenal Stream", "input-a", Some("team.ref"))],
            }])
            .into_source(),
            epg: None,
            managed_epg: crate::fetched_playlist::ManagedEpg::default(),
        },
        crate::fetched_playlist::FetchedPlaylist {
            input: &input_b,
            source: MemoryPlaylistSource::new(vec![PlaylistGroup {
                id: 2,
                title: "Sports".intern(),
                xtream_cluster: XtreamCluster::Live,
                channels: vec![live_channel("Other Stream", "input-b", None)],
            }])
            .into_source(),
            epg: None,
            managed_epg: crate::fetched_playlist::ManagedEpg::default(),
        },
    ];
    let mut stats = HashMap::new();
    let mut errors = Vec::new();
    let mut prepared = super::super::target::prepare_playlist_for_target(
        &ctx,
        &mut playlists,
        &target,
        &mut stats,
        &mut errors,
        ClusterFlags::empty(),
        false,
        &HashMap::new(),
        &Arc::default(),
        &Arc::default(),
    )
    .await
    .expect("target preparation");

    let merged = finalize_target_epg(&mut prepared).expect("EPG produced");
    let ref_ch = merged.children.iter().find(|c| c.id.as_ref() == "team.ref").expect("referenced guide present");
    assert_eq!(ref_ch.title.as_deref(), Some("Arsenal TV"));
    assert_eq!(ref_ch.icon.as_deref(), Some("https://img/arsenal.png"));
    assert_eq!(ref_ch.programmes.len(), 1);
    assert_eq!(ref_ch.programmes[0].title.as_deref(), Some("Referenced Guide Show"));
    assert!(merged.children.iter().all(|c| c.id.as_ref() != "team.unref"));

    // No managed items -> guide channels land on the first input slice processed (input-a).
    let guide_only_host = ScriptedManagedEpgHost::new(shared::model::ManagedChannelsOutput {
        items: vec![],
        programmes: vec![programme("team.ref", 300, 400, "Referenced Guide Show")],
        guide_channels: vec![PluginEpgChannel { id: "team.ref".into(), names: vec!["Arsenal TV".into()], icon: None }],
    });
    let guide_only_buckets = reconcile_target_managed(
        &guide_only_host,
        &target,
        &[&input_a, &input_b],
        None,
        &mut PluginRunReport::default(),
    )
    .await
    .unwrap();
    assert_eq!(guide_only_buckets[&input_a.name].epg.len(), 1);
    assert!(!guide_only_buckets.contains_key(&input_b.name));
}

/// Answers one managed-channel binding per plugin id.
#[derive(Clone, Default)]
struct MultiManagedEpgHost {
    outputs: std::collections::HashMap<String, shared::model::ManagedChannelsOutput>,
}

impl PluginHost for MultiManagedEpgHost {
    async fn managed_channels(
        &self,
        plugin: &str,
        _request: &shared::model::ManagedChannelRequest<'_>,
        _report: &mut PluginRunReport,
    ) -> Result<shared::model::ManagedChannelsOutput, PluginAbort> {
        Ok(self.outputs.get(plugin).cloned().unwrap_or_default())
    }
}

#[tokio::test]
async fn guide_channels_follow_the_input_that_receives_managed_items() {
    use shared::model::{ClusterFlags, PluginEpgChannel};
    use std::collections::HashMap;
    use tuliprox_core::model::ConfigInput;

    let dir = tempfile::tempdir().unwrap();
    let mut outputs = HashMap::new();
    outputs.insert(
        "guides".to_string(),
        shared::model::ManagedChannelsOutput {
            items: vec![],
            programmes: vec![programme("team.ref", 300, 400, "Team Schedule")],
            guide_channels: vec![PluginEpgChannel {
                id: "team.ref".into(),
                names: vec!["Arsenal TV".into()],
                icon: None,
            }],
        },
    );
    outputs.insert(
        "items".to_string(),
        shared::model::ManagedChannelsOutput {
            items: vec![managed_item("m1", "Match B", "input-b", Some("b.item"), "")],
            programmes: vec![programme("b.item", 100, 200, "B Game")],
            guide_channels: vec![],
        },
    );
    let host = MultiManagedEpgHost { outputs };
    let input_a = ConfigInput { name: "input-a".intern(), ..ConfigInput::default() };
    let input_b = ConfigInput { name: "input-b".intern(), ..ConfigInput::default() };
    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.managed_channels = vec![
        shared::model::ManagedChannelBinding {
            plugin: PluginRef::new("guides").unwrap(),
            stage: shared::model::ManagedChannelStage::AfterFilter,
        },
        shared::model::ManagedChannelBinding {
            plugin: PluginRef::new("items").unwrap(),
            stage: shared::model::ManagedChannelStage::AfterFilter,
        },
    ];
    let ctx = managed_epg_test_ctx(dir.path(), host);
    let mut playlists = vec![
        crate::fetched_playlist::FetchedPlaylist {
            input: &input_a,
            source: MemoryPlaylistSource::new(vec![PlaylistGroup {
                id: 1,
                title: "Sports".intern(),
                xtream_cluster: XtreamCluster::Live,
                channels: vec![live_channel("Provider A", "input-a", None)],
            }])
            .into_source(),
            epg: None,
            managed_epg: crate::fetched_playlist::ManagedEpg::default(),
        },
        crate::fetched_playlist::FetchedPlaylist {
            input: &input_b,
            source: MemoryPlaylistSource::new(vec![PlaylistGroup {
                id: 2,
                title: "Sports".intern(),
                xtream_cluster: XtreamCluster::Live,
                channels: vec![live_channel("Arsenal Stream", "input-b", Some("team.ref"))],
            }])
            .into_source(),
            epg: None,
            managed_epg: crate::fetched_playlist::ManagedEpg::default(),
        },
    ];
    let mut stats = HashMap::new();
    let mut errors = Vec::new();
    let mut prepared = super::super::target::prepare_playlist_for_target(
        &ctx,
        &mut playlists,
        &target,
        &mut stats,
        &mut errors,
        ClusterFlags::empty(),
        false,
        &HashMap::new(),
        &Arc::default(),
        &Arc::default(),
    )
    .await
    .expect("target preparation");

    assert!(errors.is_empty());
    let injected = prepared
        .epg
        .iter()
        .find(|epg| epg.children.iter().any(|channel| channel.id.as_ref() == "team.ref"))
        .expect("the guide channel is injected");
    assert_eq!(
        injected.input_name.as_deref(),
        Some("input-b"),
        "the guide follows the input that receives managed items, not the first input"
    );
    assert!(injected.children.iter().any(|channel| channel.id.as_ref() == "b.item"));

    let merged = finalize_target_epg(&mut prepared).expect("EPG produced");
    let guide = merged.children.iter().find(|channel| channel.id.as_ref() == "team.ref").expect("team.ref kept");
    assert_eq!(guide.programmes.len(), 1);
    assert_eq!(guide.programmes[0].title.as_deref(), Some("Team Schedule"));
}

#[tokio::test]
async fn input_and_target_bindings_merge_one_channel_per_epg_id() {
    use shared::model::{ClusterFlags, EpgChannel};
    use std::collections::HashMap;
    use tuliprox_core::model::ConfigInput;

    let dir = tempfile::tempdir().unwrap();
    let input_epg = EpgChannel {
        id: "shared.id".intern(),
        title: Some("Shared".intern()),
        icon: None,
        programmes: vec![
            programme("shared.id", 100, 200, "Input Early"),
            programme("shared.id", 300, 400, "Input Late"),
        ],
    };
    let host = ScriptedManagedEpgHost::new(shared::model::ManagedChannelsOutput {
        items: vec![managed_item("m1", "Shared Channel", "provider", Some("shared.id"), "")],
        // The first contribution repeats the input-level window; only the second window is new.
        programmes: vec![
            programme("shared.id", 100, 200, "Target Copy"),
            programme("shared.id", 500, 600, "Target Late"),
        ],
        guide_channels: vec![],
    });
    let ctx = managed_epg_test_ctx(dir.path(), host);
    let input = ConfigInput { name: "provider".intern(), ..ConfigInput::default() };
    let mut playlists = vec![crate::fetched_playlist::FetchedPlaylist {
        input: &input,
        source: MemoryPlaylistSource::new(vec![PlaylistGroup {
            id: 1,
            title: "Sports".intern(),
            xtream_cluster: XtreamCluster::Live,
            channels: vec![live_channel("Provider", "provider", None)],
        }])
        .into_source(),
        epg: None,
        managed_epg: crate::fetched_playlist::ManagedEpg {
            input: Some(Arc::from(vec![input_epg])),
            ..crate::fetched_playlist::ManagedEpg::default()
        },
    }];
    let mut target = ConfigTarget::from(&ConfigTargetDto::default());
    target.managed_channels = vec![shared::model::ManagedChannelBinding {
        plugin: PluginRef::new("bridge").unwrap(),
        stage: shared::model::ManagedChannelStage::AfterFilter,
    }];

    let mut stats = HashMap::new();
    let mut errors = Vec::new();
    let mut prepared = super::super::target::prepare_playlist_for_target(
        &ctx,
        &mut playlists,
        &target,
        &mut stats,
        &mut errors,
        ClusterFlags::empty(),
        false,
        &HashMap::new(),
        &Arc::default(),
        &Arc::default(),
    )
    .await
    .expect("target preparation");

    assert!(errors.is_empty());
    let merged = finalize_target_epg(&mut prepared).expect("EPG produced");
    let shared: Vec<_> =
        merged.children.iter().filter(|channel| channel.id.eq_ignore_ascii_case("shared.id")).collect();
    assert_eq!(shared.len(), 1, "input-level and target-level data share one guide channel");
    let windows: Vec<_> = shared[0]
        .programmes
        .iter()
        .map(|programme| (programme.start, programme.stop, programme.title.as_deref()))
        .collect();
    assert_eq!(
        windows,
        vec![(100, 200, Some("Input Early")), (300, 400, Some("Input Late")), (500, 600, Some("Target Late")),]
    );
}

#[tokio::test]
async fn smart_match_fuzzy_and_match_channel_do_not_rewrite_managed_epg_id() {
    use shared::model::{ClusterFlags, ConfigTargetOptions, EpgOutputOptions, EpgSmartMatchConfigDto};
    use std::collections::HashMap;
    use tuliprox_core::model::{ConfigInput, EpgSmartMatchConfig};

    let dir = tempfile::tempdir().unwrap();
    let (mut epg_cfg, guide) = xmltv_guide(
        dir.path(),
        "smart.xml",
        r#"<tv>
  <channel id="real.arsenal"><display-name>Arsenal</display-name></channel>
  <programme start="20261129120000 +0000" stop="20261129130000 +0000" channel="real.arsenal">
    <title>Real Arsenal Show</title>
  </programme>
</tv>"#,
    );
    let mut smart_dto =
        EpgSmartMatchConfigDto { enabled: true, fuzzy_matching: true, ..EpgSmartMatchConfigDto::default() };
    smart_dto.prepare().unwrap();
    epg_cfg.smart_match = Some(EpgSmartMatchConfig::from(smart_dto));

    let mut host = ScriptedManagedEpgHost::new(shared::model::ManagedChannelsOutput {
        items: vec![managed_item("m1", "Arsenal", "provider", Some("matchday.arsenal"), "")],
        programmes: vec![programme("matchday.arsenal", 7_000, 8_000, "Arsenal vs Chelsea")],
        guide_channels: vec![],
    });
    host.match_answer = Some("real.arsenal".to_string());
    let match_calls = Arc::clone(&host.match_calls);

    let ctx = managed_epg_test_ctx(dir.path(), host);
    let input = ConfigInput { name: "provider".intern(), epg: Some(epg_cfg), ..ConfigInput::default() };
    let mut playlists = vec![crate::fetched_playlist::FetchedPlaylist {
        input: &input,
        source: MemoryPlaylistSource::new(vec![PlaylistGroup {
            id: 1,
            title: "Sports".intern(),
            xtream_cluster: XtreamCluster::Live,
            channels: vec![live_channel("Provider", "provider", None)],
        }])
        .into_source(),
        epg: Some(guide),
        managed_epg: crate::fetched_playlist::ManagedEpg::default(),
    }];
    let mut target = ConfigTarget::from(&ConfigTargetDto {
        options: Some(ConfigTargetOptions {
            epg_output: EpgOutputOptions { clear_invalid_ids: true, ..Default::default() },
            ..Default::default()
        }),
        ..Default::default()
    });
    target.managed_channels = vec![shared::model::ManagedChannelBinding {
        plugin: PluginRef::new("bridge").unwrap(),
        stage: shared::model::ManagedChannelStage::AfterFilter,
    }];

    let mut stats = HashMap::new();
    let mut errors = Vec::new();
    let mut prepared = super::super::target::prepare_playlist_for_target(
        &ctx,
        &mut playlists,
        &target,
        &mut stats,
        &mut errors,
        ClusterFlags::empty(),
        false,
        &HashMap::new(),
        &Arc::default(),
        &Arc::default(),
    )
    .await
    .expect("target preparation");

    let managed_out = prepared
        .playlist
        .iter()
        .flat_map(|g| &g.channels)
        .find(|c| c.header.id.as_ref() == "plugin:m1")
        .expect("managed item survives");
    assert_eq!(managed_out.header.epg_channel_id.as_deref(), Some("matchday.arsenal"));
    assert!(!match_calls.lock().unwrap().iter().any(|name| name == "Arsenal"));

    let merged = finalize_target_epg(&mut prepared).expect("EPG produced");
    let ch = merged.children.iter().find(|c| c.id.as_ref() == "matchday.arsenal").expect("managed epg present");
    assert_eq!(ch.programmes.len(), 1);
    assert_eq!(ch.programmes[0].title.as_deref(), Some("Arsenal vs Chelsea"));
}

#[tokio::test]
async fn two_targets_binding_on_one_does_not_leak_plugin_programmes_to_other() {
    use shared::model::ClusterFlags;
    use std::collections::HashMap;
    use tuliprox_core::model::ConfigInput;

    let dir = tempfile::tempdir().unwrap();
    let host = ScriptedManagedEpgHost::new(shared::model::ManagedChannelsOutput {
        items: vec![managed_item("m1", "Match", "provider", Some("matchday.1"), "")],
        programmes: vec![programme("matchday.1", 100, 200, "Exclusive Match")],
        guide_channels: vec![],
    });
    let ctx = managed_epg_test_ctx(dir.path(), host);
    let input = ConfigInput { name: "provider".intern(), ..ConfigInput::default() };
    let mut playlists = vec![crate::fetched_playlist::FetchedPlaylist {
        input: &input,
        source: MemoryPlaylistSource::new(vec![PlaylistGroup {
            id: 1,
            title: "Sports".intern(),
            xtream_cluster: XtreamCluster::Live,
            channels: vec![live_channel("Provider", "provider", None)],
        }])
        .into_source(),
        epg: None,
        managed_epg: crate::fetched_playlist::ManagedEpg::default(),
    }];

    let mut bound = ConfigTarget::from(&ConfigTargetDto { name: "Bound".into(), ..Default::default() });
    bound.managed_channels = vec![shared::model::ManagedChannelBinding {
        plugin: PluginRef::new("bridge").unwrap(),
        stage: shared::model::ManagedChannelStage::AfterFilter,
    }];
    let unbound = ConfigTarget::from(&ConfigTargetDto { name: "Unbound".into(), ..Default::default() });

    let mut stats = HashMap::new();
    let mut errors = Vec::new();
    let mut prep_bound = super::super::target::prepare_playlist_for_target(
        &ctx,
        &mut playlists,
        &bound,
        &mut stats,
        &mut errors,
        ClusterFlags::empty(),
        false,
        &HashMap::new(),
        &Arc::default(),
        &Arc::default(),
    )
    .await
    .expect("bound target");

    let mut prep_unbound = super::super::target::prepare_playlist_for_target(
        &ctx,
        &mut playlists,
        &unbound,
        &mut stats,
        &mut errors,
        ClusterFlags::empty(),
        true,
        &HashMap::new(),
        &Arc::default(),
        &Arc::default(),
    )
    .await
    .expect("unbound target");

    let bound_epg = finalize_target_epg(&mut prep_bound).expect("bound target has EPG");
    assert_eq!(bound_epg.children.len(), 1);
    assert_eq!(bound_epg.children[0].id.as_ref(), "matchday.1");
    assert!(finalize_target_epg(&mut prep_unbound).is_none());
}

#[tokio::test]
async fn target_without_managed_bindings_produces_identical_epg() {
    use shared::model::ClusterFlags;
    use std::collections::HashMap;
    use tuliprox_core::model::ConfigInput;

    let dir = tempfile::tempdir().unwrap();
    let xml = r#"<tv>
  <channel id="bbc.one"><display-name>BBC One</display-name></channel>
  <programme start="20261129120000 +0000" stop="20261129130000 +0000" channel="bbc.one">
    <title>News</title>
  </programme>
</tv>"#;
    let (epg_cfg, guide) = xmltv_guide(dir.path(), "plain.xml", xml);
    let host = ScriptedManagedEpgHost::new(shared::model::ManagedChannelsOutput {
        items: vec![managed_item("m1", "Unused", "provider", Some("unused.1"), "")],
        programmes: vec![programme("unused.1", 100, 200, "Unused")],
        guide_channels: vec![],
    });

    let run = |with_host: bool| {
        let dir_path = dir.path().to_path_buf();
        let epg_cfg = epg_cfg.clone();
        let guide = guide.clone();
        let host = host.clone();
        async move {
            let input = ConfigInput { name: "provider".intern(), epg: Some(epg_cfg), ..ConfigInput::default() };
            let mut playlists = vec![crate::fetched_playlist::FetchedPlaylist {
                input: &input,
                source: MemoryPlaylistSource::new(vec![PlaylistGroup {
                    id: 1,
                    title: "News".intern(),
                    xtream_cluster: XtreamCluster::Live,
                    channels: vec![live_channel("BBC One", "provider", Some("bbc.one"))],
                }])
                .into_source(),
                epg: Some(guide),
                managed_epg: crate::fetched_playlist::ManagedEpg::default(),
            }];
            let target = ConfigTarget::from(&ConfigTargetDto::default());
            let mut stats = HashMap::new();
            let mut errors = Vec::new();
            let mut prepared = if with_host {
                let ctx = managed_epg_test_ctx(&dir_path, host);
                super::super::target::prepare_playlist_for_target(
                    &ctx,
                    &mut playlists,
                    &target,
                    &mut stats,
                    &mut errors,
                    ClusterFlags::empty(),
                    true,
                    &HashMap::new(),
                    &Arc::default(),
                    &Arc::default(),
                )
                .await
                .unwrap()
            } else {
                let ctx = managed_epg_test_ctx(&dir_path, NoPlugins);
                super::super::target::prepare_playlist_for_target(
                    &ctx,
                    &mut playlists,
                    &target,
                    &mut stats,
                    &mut errors,
                    ClusterFlags::empty(),
                    true,
                    &HashMap::new(),
                    &Arc::default(),
                    &Arc::default(),
                )
                .await
                .unwrap()
            };
            finalize_target_epg(&mut prepared).unwrap()
        }
    };

    let baseline = run(false).await;
    let with_unbound_host = run(true).await;
    let snapshot = |epg: &tuliprox_core::model::Epg| {
        epg.children
            .iter()
            .map(|c| {
                (
                    c.id.clone(),
                    c.title.clone(),
                    c.icon.clone(),
                    c.programmes.iter().map(|p| (p.start, p.stop, p.title.clone())).collect::<Vec<_>>(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(snapshot(&baseline), snapshot(&with_unbound_host));
}
