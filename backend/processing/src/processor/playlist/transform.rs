#![allow(clippy::wildcard_imports)]
use super::*;
use shared::{
    foundation::{NoPluginCalls, PluginCallBatch, PluginCallDecisions},
    model::{HookCtx, ItemOverride, PlaylistEntry, PluginAbort, PluginHook, PluginHost, PluginRunReport},
};

pub(crate) fn retain_playlist_items(
    source: &mut PlaylistSource,
    mut keep: impl FnMut(&PlaylistItem) -> bool,
) -> (Option<Vec<PlaylistGroup>>, FilterOutcome) {
    let mut groups: IndexMap<CategoryKey, PlaylistGroup> = IndexMap::new();
    let mut outcome = FilterOutcome::default();
    for pli in source.into_items() {
        if outcome.record(keep(&pli)) {
            let group_title = pli.header.group.clone();
            let cluster = pli.header.xtream_cluster;
            let cat_id = pli.header.category_id;
            let normalized_group = shared::utils::deunicode_string(&group_title).to_lowercase().intern();
            let key = (cluster, normalized_group);
            groups
                .entry(key)
                .or_insert_with(|| PlaylistGroup {
                    id: cat_id,
                    title: group_title,
                    channels: vec![],
                    xtream_cluster: cluster,
                })
                .channels
                .push(pli);
        }
    }

    let groups = if groups.is_empty() { None } else { Some(groups.into_values().collect()) };
    (groups, outcome)
}

pub fn apply_filter_to_source(source: &mut PlaylistSource, filter: &Filter) -> Option<Vec<PlaylistGroup>> {
    retain_playlist_items(source, |item| is_valid(item, filter, false)).0
}

pub(crate) fn assign_channel_no_playlist(new_playlist: &mut [PlaylistGroup]) {
    let assigned_chnos: HashSet<u32> =
        new_playlist.iter().flat_map(|g| &g.channels).filter(|c| c.header.chno != 0).map(|c| c.header.chno).collect();
    let mut chno = 1;
    for group in new_playlist {
        for chan in &mut group.channels {
            if chan.header.chno == 0 {
                while assigned_chnos.contains(&chno) {
                    chno += 1;
                }
                chan.header.chno = chno;
                chno += 1;
            }
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct RenameOutcome {
    pub inspected: usize,
    pub changed_items: usize,
    pub changed_fields: usize,
}

#[derive(Debug)]
pub struct PipelineOutcome {
    pub filter: Option<FilterOutcome>,
    pub rename: Option<RenameOutcome>,
    pub mapping: Option<MappingStageOutcome>,
    pub plugins: PluginRunReport,
    /// True when the input carried items and hidden overrides hid
    /// every one of them (managed insertions included), so an empty
    /// result is intentional and may replace the published playlist.
    pub hidden_all: bool,
    /// Items hidden overrides removed from this input, managed
    /// insertions included.
    pub hidden_removed: usize,
    /// Hidden items that would otherwise have passed the bouquet
    /// prefilter and the processing filter. Only these can prove a
    /// hide caused an empty result, so only they authorize empty
    /// publication.
    pub hidden_eligible_removed: usize,
    /// Clones of the eligible hidden items of this input, kept so
    /// the target can tell which filtered outputs a hide emptied.
    pub hidden_eligible_items: Vec<PlaylistItem>,
    /// The eligible hidden items in their groups, kept so the
    /// target can replay the post-pipeline stages on them and read
    /// the same final values the output filters see for survivors.
    pub hidden_eligible_groups: Vec<PlaylistGroup>,
    /// Clusters that lost at least one eligible item to a hidden
    /// override.
    pub hidden_empty_clusters: ClusterFlags,
}

impl Default for PipelineOutcome {
    fn default() -> Self {
        Self {
            filter: None,
            rename: None,
            mapping: None,
            plugins: PluginRunReport::default(),
            hidden_all: false,
            hidden_removed: 0,
            hidden_eligible_removed: 0,
            hidden_eligible_items: Vec::new(),
            hidden_eligible_groups: Vec::new(),
            hidden_empty_clusters: ClusterFlags::empty(),
        }
    }
}

fn cluster_flag(cluster: XtreamCluster) -> ClusterFlags {
    match cluster {
        XtreamCluster::Live => ClusterFlags::Live,
        XtreamCluster::Video => ClusterFlags::Vod,
        XtreamCluster::Series => ClusterFlags::Series,
    }
}

impl PipelineOutcome {
    /// The merge identity for `hidden_all`: merging every input
    /// into a fresh aggregate keeps an all-hidden target true
    /// only when the aggregate starts true, because `merge`
    /// ANDs the flag per input.
    pub(crate) fn hidden_aggregate() -> Self { Self { hidden_all: true, ..Self::default() } }

    pub(crate) fn merge(&mut self, other: Self) {
        self.hidden_all = self.hidden_all && other.hidden_all;
        self.hidden_removed += other.hidden_removed;
        self.hidden_eligible_removed += other.hidden_eligible_removed;
        // Eligible items and groups do not merge: the target takes
        // the per-input groups out before merging and accumulates
        // the post-stage values itself.
        self.hidden_empty_clusters.insert(other.hidden_empty_clusters);
        self.plugins.merge(other.plugins);
        if let Some(value) = other.filter {
            let outcome = self.filter.get_or_insert_with(FilterOutcome::default);
            outcome.inspected += value.inspected;
            outcome.retained += value.retained;
            outcome.removed += value.removed;
        }
        if let Some(value) = other.rename {
            let outcome = self.rename.get_or_insert_with(RenameOutcome::default);
            outcome.inspected += value.inspected;
            outcome.changed_items += value.changed_items;
            outcome.changed_fields += value.changed_fields;
        }
        if let Some(value) = other.mapping {
            let outcome = self.mapping.get_or_insert_with(MappingStageOutcome::default);
            outcome.inspected += value.inspected;
            outcome.matched_rules += value.matched_rules;
            outcome.emitted_items += value.emitted_items;
            outcome.changed_fields.extend(value.changed_fields);
            outcome.diagnostics += value.diagnostics;
            outcome.reported_diagnostics += value.reported_diagnostics;
            outcome.virtual_origins.extend(value.virtual_origins);
        }
    }

    pub(crate) fn to_stats(&self) -> PipelineStats {
        PipelineStats {
            inspected: self.filter.as_ref().map_or(0, |outcome| outcome.inspected),
            retained: self.filter.as_ref().map_or(0, |outcome| outcome.retained),
            removed: self.filter.as_ref().map_or(0, |outcome| outcome.removed),
            renamed_items: self.rename.as_ref().map_or(0, |outcome| outcome.changed_items),
            renamed_fields: self.rename.as_ref().map_or(0, |outcome| outcome.changed_fields),
            matched_mapping_rules: self.mapping.as_ref().map_or(0, |outcome| outcome.matched_rules),
            emitted_items: self.mapping.as_ref().map_or(0, |outcome| outcome.emitted_items),
            mapping_diagnostics: self.mapping.as_ref().map_or(0, |outcome| outcome.diagnostics),
            plugins: self.plugins.clone(),
        }
    }
}

pub(crate) fn exec_rename(pli: &mut PlaylistItem, rename: Option<&Vec<ConfigRename>>) -> usize {
    let mut changed_fields = 0;
    if let Some(renames) = rename {
        if !renames.is_empty() {
            let result = pli;
            for r in renames {
                let value = get_field_value(result, r.field);
                let cap = shared::model::apply_rename_replacement(&r.pattern, &r.new_name, &value);
                if log_enabled!(log::Level::Debug) && *value != *cap {
                    trace_if_enabled!("Renamed {}={value} to {cap}", &r.field);
                }
                if *value != *cap && set_field_value(result, r.field, cap.as_ref()) {
                    changed_fields += 1;
                }
            }
        }
    }
    changed_fields
}

pub(crate) struct ChannelMappingOutcome {
    /// `None` only when a Rhai script overwrote the reserved `item` variable. The item cannot be
    /// recovered in that case, so the channel is discarded instead of reappearing unmodified.
    pub(crate) channel: Option<PlaylistItem>,
    pub(crate) virtual_items: Vec<PlaylistItem>,
    pub(crate) matched_rules: usize,
    pub(crate) changed_fields: HashSet<String>,
    pub(crate) diagnostics: Vec<String>,
}

pub(crate) const MAPPING_DIAGNOSTIC_LIMIT: usize = 10;

#[derive(Debug, Default)]
pub struct MappingStageOutcome {
    pub inspected: usize,
    pub matched_rules: usize,
    pub emitted_items: usize,
    pub changed_fields: HashSet<String>,
    pub diagnostics: usize,
    pub reported_diagnostics: usize,
    /// `(source, emitted)` uuids of every virtual item (favourite
    /// rows) in emission order, so a hide of the source also hides
    /// the rows it emitted, also through chained emissions.
    pub(crate) virtual_origins: Vec<(UUIDType, UUIDType)>,
}

impl MappingStageOutcome {
    pub(crate) fn record(&mut self, mapping_id: &str, outcome: &ChannelMappingOutcome) {
        self.inspected += 1;
        self.matched_rules += outcome.matched_rules;
        self.emitted_items += outcome.virtual_items.len();
        self.changed_fields.extend(outcome.changed_fields.iter().cloned());
        self.diagnostics += outcome.diagnostics.len();
        for diagnostic in &outcome.diagnostics {
            if self.reported_diagnostics >= MAPPING_DIAGNOSTIC_LIMIT {
                break;
            }
            warn!("Mapping '{mapping_id}' {diagnostic}");
            self.reported_diagnostics += 1;
        }
    }
}

pub(crate) fn map_channel(mut channel: PlaylistItem, mapping: &CompiledMapping) -> ChannelMappingOutcome {
    let mut matched_rules = 0;
    let mut virtual_items = vec![];
    let mut changed_fields = HashSet::new();
    let mut diagnostics = Vec::new();
    if !mapping.rules.is_empty() {
        let templates = mapping.templates.as_deref();
        let script_templates = mapping.templates.as_ref().map(Arc::clone);
        for (rule_index, rule) in mapping.rules.iter().enumerate() {
            let matched = {
                let provider = ValueProvider { pli: &channel, match_as_ascii: mapping.match_as_ascii };
                rule.filter.filter(&provider)
            };
            if !matched {
                continue;
            }
            matched_rules += 1;
            let rule_label = rule.name.as_deref().map_or_else(|| (rule_index + 1).to_string(), str::to_string);
            match &rule.program {
                MappingProgram::Dsl(script) => {
                    let mut accessor = ValueAccessor {
                        pli: &mut channel,
                        virtual_items: vec![],
                        match_as_ascii: mapping.match_as_ascii,
                        changed_fields: vec![],
                    };
                    let outcome = script.eval(&mut accessor, templates);
                    changed_fields.extend(outcome.changed_fields.iter().cloned());
                    for diagnostic in outcome.diagnostics {
                        diagnostics.push(format!(
                            "rule '{rule_label}' failed for channel '{}' at statement {}: {}",
                            accessor.pli.header.name,
                            diagnostic.statement + 1,
                            diagnostic.message
                        ));
                    }
                    virtual_items.extend(accessor.virtual_items.into_iter().map(|(_, pli)| pli));
                }
                MappingProgram::Rhai(script) => {
                    let context = MappingScriptContext::new(script_templates.clone(), mapping.match_as_ascii);
                    let channel_name = Arc::clone(&channel.header.name);
                    let outcome = script.eval(channel, context);
                    let Some(mapped) = outcome.item else {
                        virtual_items.extend(outcome.virtual_items);
                        diagnostics.extend(outcome.diagnostics.into_iter().map(|diagnostic| {
                            format!("rule '{rule_label}' failed for channel '{channel_name}': {diagnostic}")
                        }));
                        return ChannelMappingOutcome {
                            channel: None,
                            virtual_items,
                            matched_rules,
                            changed_fields,
                            diagnostics,
                        };
                    };
                    channel = mapped;
                    changed_fields.extend(outcome.changed_fields);
                    virtual_items.extend(outcome.virtual_items);
                    // Neutral verb: a Rhai diagnostic covers both a failed evaluation and an
                    // assignment the item refused while the script kept running.
                    diagnostics.extend(outcome.diagnostics.into_iter().map(|diagnostic| {
                        format!("rule '{rule_label}' on channel '{}': {diagnostic}", channel.header.name)
                    }));
                }
            }
        }
    }
    ChannelMappingOutcome { channel: Some(channel), virtual_items, matched_rules, changed_fields, diagnostics }
}

pub(crate) fn map_playlist_at_stage(
    source: &mut PlaylistSource,
    target: &ConfigTarget,
    stage: MappingStage,
    duplicates: Option<&mut HashSet<UUIDType>>,
) -> Option<Vec<PlaylistGroup>> {
    let mapping_binding = target.mapping.load();
    let mappings = mapping_binding.as_ref()?;
    if mappings.for_stage(stage).is_empty() {
        return None;
    }
    let items = source.into_items().collect::<Vec<_>>();
    let (mapped_items, _outcome) = map_items_with_mappings_at_stage(items, mappings, stage, duplicates);
    Some(group_mapped_items(mapped_items))
}

pub(crate) fn has_mapping_stage(target: &ConfigTarget, stage: MappingStage) -> bool {
    target.mapping.load().as_ref().is_some_and(|mappings| !mappings.for_stage(stage).is_empty())
}

pub(crate) fn map_items_at_stage(
    mapped_items: Vec<PlaylistItem>,
    target: &ConfigTarget,
    stage: MappingStage,
    duplicates: Option<&mut HashSet<UUIDType>>,
) -> Option<(Vec<PlaylistItem>, MappingStageOutcome)> {
    let mapping_binding = target.mapping.load();
    let mappings = mapping_binding.as_ref()?;
    (!mappings.for_stage(stage).is_empty())
        .then(|| map_items_with_mappings_at_stage(mapped_items, mappings, stage, duplicates))
}

fn map_items_with_mappings_at_stage(
    mut mapped_items: Vec<PlaylistItem>,
    mappings: &tuliprox_core::model::CompiledTargetMappings,
    stage: MappingStage,
    duplicates: Option<&mut HashSet<UUIDType>>,
) -> (Vec<PlaylistItem>, MappingStageOutcome) {
    let valid_mappings = mappings.for_stage(stage);
    let original_ids = if duplicates.is_some() {
        Some(mapped_items.iter().map(|item| *item.header.get_uuid()).collect::<HashSet<_>>())
    } else {
        None
    };
    let mut stage_outcome = MappingStageOutcome::default();
    for mapping in valid_mappings {
        let mut next_items = Vec::with_capacity(mapped_items.len());
        for channel in mapped_items {
            let source = resolve_item_uuid(&channel);
            let outcome = map_channel(channel, mapping);
            stage_outcome.record(&mapping.id, &outcome);
            if let Some(source) = source {
                stage_outcome.virtual_origins.extend(
                    outcome.virtual_items.iter().filter_map(resolve_item_uuid).map(|emitted| (source, emitted)),
                );
            }
            if let Some(channel) = outcome.channel {
                next_items.push(channel);
            }
            next_items.extend(outcome.virtual_items);
        }
        mapped_items = next_items;
    }
    debug!(
        "Mapping stage {stage:?}: inspected={}, matched_rules={}, emitted={}, changed_fields={}, diagnostics={}, suppressed_diagnostics={}",
        stage_outcome.inspected,
        stage_outcome.matched_rules,
        stage_outcome.emitted_items,
        stage_outcome.changed_fields.len(),
        stage_outcome.diagnostics,
        stage_outcome.diagnostics.saturating_sub(stage_outcome.reported_diagnostics)
    );
    let suppressed = stage_outcome.diagnostics.saturating_sub(stage_outcome.reported_diagnostics);
    if suppressed > 0 {
        warn!("Mapping stage {stage:?} suppressed {suppressed} additional diagnostics");
    }
    if let (Some(original_ids), Some(duplicates)) = (original_ids, duplicates) {
        mapped_items.retain(|item| {
            let uuid = *item.header.get_uuid();
            original_ids.contains(&uuid) || duplicates.insert(uuid)
        });
    }
    (mapped_items, stage_outcome)
}

pub(crate) fn group_mapped_items(items: Vec<PlaylistItem>) -> Vec<PlaylistGroup> {
    let mut groups: IndexMap<CategoryKey, PlaylistGroup> = IndexMap::new();
    let mut group_id = 0;
    for channel in items {
        let group_title = channel.header.group.clone();
        let cluster = channel.header.xtream_cluster;
        groups
            .entry((cluster, group_title.clone()))
            .or_insert_with(|| {
                group_id += 1;
                PlaylistGroup { id: group_id, title: group_title, channels: Vec::new(), xtream_cluster: cluster }
            })
            .channels
            .push(channel);
    }
    groups.into_values().collect()
}

pub(crate) fn map_playlist_counter(target: &ConfigTarget, playlist: &mut [PlaylistGroup]) {
    if let Some(guard) = &*target.mapping.load() {
        for mapping in &guard.all {
            for counter in &mapping.counters {
                // fresh per target/call. No shared atomic, no cross-refresh carry-over.
                let mut current = counter.start;
                for plg in &mut *playlist {
                    for channel in &mut plg.channels {
                        let provider = ValueProvider { pli: channel, match_as_ascii: mapping.match_as_ascii };
                        if counter.filter.filter(&provider) {
                            let cntval = current;
                            current += 1;
                            let padded_cntval = if counter.padding > 0 {
                                format!("{:0width$}", cntval, width = counter.padding as usize)
                            } else {
                                cntval.to_string()
                            };
                            let new_value = if counter.modifier == CounterModifier::Assign {
                                padded_cntval
                            } else {
                                let value = channel
                                    .header
                                    .get(counter.field)
                                    .map_or_else(String::new, |field_value| field_value.as_cow().into_owned());
                                if counter.modifier == CounterModifier::Suffix {
                                    format!("{value}{}{padded_cntval}", counter.concat)
                                } else {
                                    format!("{padded_cntval}{}{value}", counter.concat)
                                }
                            };
                            channel.header.set(counter.field, new_value.as_str());
                        }
                    }
                }
            }
        }
    }
}

pub type ProcessingPipe = Vec<TransformStage>;

pub(crate) fn get_processing_pipe(target: &ConfigTarget) -> ProcessingPipe {
    target.execution_plan.transform_stages.clone()
}

#[derive(Clone, Copy)]
pub(crate) enum GroupingPolicy {
    NormalizedCategory,
    ExactCategory,
    ExactSequential,
}

#[derive(Default)]
pub(crate) struct ManagedStageItems {
    pub(crate) before: Vec<PlaylistItem>,
    pub(crate) after: Vec<PlaylistItem>,
    pub(crate) epg: Vec<shared::model::EpgChannel>,
}
impl ManagedStageItems {
    pub(crate) fn is_empty(&self) -> bool { self.before.is_empty() && self.after.is_empty() }
}

pub(crate) struct TransformBuffer<'a> {
    pub(crate) items: Vec<PlaylistItem>,
    pub(crate) grouping: GroupingPolicy,
    pub(crate) managed: ManagedStageItems,
    pub(crate) locked: Option<&'a HashMap<UUIDType, Arc<ItemOverride>>>,
}

impl<'a> TransformBuffer<'a> {
    pub(crate) fn new(items: Vec<PlaylistItem>, locked: Option<&'a HashMap<UUIDType, Arc<ItemOverride>>>) -> Self {
        Self { items, grouping: GroupingPolicy::ExactCategory, locked, managed: ManagedStageItems::default() }
    }

    pub(crate) fn apply_filter(&mut self, target: &ConfigTarget) -> FilterOutcome {
        self.apply_filter_with(target, &NoPluginCalls)
    }

    /// [`Self::apply_filter`] with the answers of the filter's `plugin.<id>.<fn>(…)`
    /// terms, prepared by [`Self::prepare_filter_calls`] over the items in their
    /// current order. `retain` visits them in that order, so the running count is
    /// the item index the decisions are aligned to.
    pub(crate) fn apply_filter_with<D: PluginCallDecisions>(
        &mut self,
        target: &ConfigTarget,
        decisions: &D,
    ) -> FilterOutcome {
        let mut outcome = FilterOutcome::default();
        let mut index = 0;
        self.items.retain(|item| {
            let provider = ValueProvider { pli: item, match_as_ascii: false };
            let keep =
                target.filter.processing.as_ref().is_none_or(|filter| filter.filter_with(&provider, decisions, index));
            index += 1;
            outcome.record(keep)
        });
        self.normalize_filter_grouping();
        outcome
    }

    /// The prepare half of the processing filter's plugin terms (plan §7,
    /// pattern 2): one `eval-filter-batch` per term over the buffered items, in
    /// order. `None` when the filter has no plugin term, so ordinary filters
    /// never build a batch. A failed call answers `false` for every item and is
    /// counted in `report`.
    pub(crate) async fn prepare_filter_calls<P: PluginHost>(
        &self,
        target: &ConfigTarget,
        plugins: &P,
        ctx: &HookCtx<'_>,
        report: &mut PluginRunReport,
    ) -> Option<PluginCallBatch> {
        let mut calls = target.filter.processing.as_ref()?.plugin_calls().peekable();
        calls.peek()?;
        let items: Vec<&PlaylistItem> = self.items.iter().collect();
        let mut batch = PluginCallBatch::new(items.len());
        for call in calls {
            let decisions = plugins.eval_filter_batch(call.plugin, call.func, call.args, ctx, &items, report).await;
            if !batch.set(call.index, decisions) {
                log::warn!(
                    "plugin {} filter function {} returned the wrong number of decisions; the term is false",
                    call.plugin,
                    call.func
                );
            }
        }
        Some(batch)
    }

    pub(crate) fn normalize_filter_grouping(&mut self) {
        self.grouping = GroupingPolicy::NormalizedCategory;
        self.reorder_for_grouping();
    }

    pub(crate) fn apply_rename(&mut self, target: &ConfigTarget) -> Option<RenameOutcome> {
        let renames = target.rename.as_ref().filter(|renames| !renames.is_empty())?;
        let mut outcome = RenameOutcome::default();
        for item in &mut self.items {
            outcome.inspected += 1;
            let changed_fields = exec_rename(item, Some(renames));
            outcome.changed_fields += changed_fields;
            outcome.changed_items += usize::from(changed_fields > 0);
        }
        self.grouping = GroupingPolicy::ExactCategory;
        self.reorder_for_grouping();
        Some(outcome)
    }

    pub(crate) fn apply_mapping(&mut self, target: &ConfigTarget, stage: MappingStage) -> Option<MappingStageOutcome> {
        if !has_mapping_stage(target, stage) {
            return None;
        }
        let items = std::mem::take(&mut self.items);
        let (items, outcome) = map_items_at_stage(items, target, stage, None)
            .expect("mapping stage applicability was checked before consuming the buffer");
        self.items = items;
        self.grouping = GroupingPolicy::ExactSequential;
        self.reorder_for_grouping();
        Some(outcome)
    }

    pub(crate) fn reapply_locked(&mut self) -> bool {
        let Some(locked) = self.locked.filter(|l| !l.is_empty()) else {
            return false;
        };
        let moved = reapply_target_overrides(self.items.iter_mut(), locked);
        if moved {
            self.reorder_for_grouping();
        }
        moved
    }

    pub(crate) fn reorder_for_grouping(&mut self) {
        let mut buckets: IndexMap<CategoryKey, Vec<PlaylistItem>> = IndexMap::new();
        for item in std::mem::take(&mut self.items) {
            let title = item.header.group.clone();
            let key_title = match self.grouping {
                GroupingPolicy::NormalizedCategory => shared::utils::deunicode_string(&title).to_lowercase().intern(),
                GroupingPolicy::ExactCategory | GroupingPolicy::ExactSequential => title,
            };
            buckets.entry((item.header.xtream_cluster, key_title)).or_default().push(item);
        }
        self.items = buckets.into_values().flatten().collect();
    }

    pub(crate) fn into_groups(self) -> Vec<PlaylistGroup> { group_items(self.items, self.grouping) }

    /// Run a plugin stage hook over the buffer (plan §7 *Dispatcher*). The
    /// host drops and rewrites items in place; a rewritten `group` is
    /// regrouped here, by the buffer, never by the host. The buffer keeps the
    /// grouping policy of the stage it is in: a hook before the filter or
    /// between stages must not switch it.
    pub(crate) async fn run_playlist_hook<P: PluginHost>(
        &mut self,
        plugins: &P,
        hook: PluginHook,
        ctx: &HookCtx<'_>,
        report: &mut PluginRunReport,
    ) -> Result<(), PluginAbort> {
        let mut run = PluginRunReport::default();
        plugins.on_stage(hook, ctx, &mut self.items, &mut run).await?;
        if run.hooks.iter().any(|stats| stats.modified > 0) {
            self.reorder_for_grouping();
        }
        report.merge(run);
        Ok(())
    }
}

pub(crate) fn group_items(items: Vec<PlaylistItem>, policy: GroupingPolicy) -> Vec<PlaylistGroup> {
    let mut groups: IndexMap<CategoryKey, PlaylistGroup> = IndexMap::new();
    let mut next_group_id = 0;
    for item in items {
        let title = item.header.group.clone();
        let cluster = item.header.xtream_cluster;
        let key_title = match policy {
            GroupingPolicy::NormalizedCategory => shared::utils::deunicode_string(&title).to_lowercase().intern(),
            GroupingPolicy::ExactCategory | GroupingPolicy::ExactSequential => title.clone(),
        };
        groups
            .entry((cluster, key_title))
            .or_insert_with(|| {
                let id = match policy {
                    GroupingPolicy::ExactSequential => {
                        next_group_id += 1;
                        next_group_id
                    }
                    GroupingPolicy::NormalizedCategory | GroupingPolicy::ExactCategory => item.header.category_id,
                };
                PlaylistGroup { id, title, channels: Vec::new(), xtream_cluster: cluster }
            })
            .channels
            .push(item);
    }
    groups.into_values().collect()
}

fn apply_stage(
    buffer: &mut TransformBuffer<'_>,
    outcome: &mut PipelineOutcome,
    target: &ConfigTarget,
    stage: TransformStage,
    filter_calls: Option<&PluginCallBatch>,
) {
    match stage {
        TransformStage::Filter => {
            if target.filter.processing.is_some() {
                outcome.filter = Some(match filter_calls {
                    Some(decisions) => buffer.apply_filter_with(target, decisions),
                    None => buffer.apply_filter(target),
                });
            } else {
                buffer.normalize_filter_grouping();
            }
        }
        TransformStage::Rename => {
            outcome.rename = buffer.apply_rename(target);
            buffer.reapply_locked();
        }
        TransformStage::Map => {
            outcome.mapping = buffer.apply_mapping(target, MappingStage::Processing);
            buffer.reapply_locked();
        }
    }
}

/// Runs the target's transform stages over one input's items, awaiting plugin
/// stage hooks between them.
///
/// The stages themselves stay synchronous; only the loop is async. With
/// [`NoPlugins`] `wants` is constant `false`, so no hook future is ever built.
pub(crate) async fn execute_pipeline_on_items<P: PluginHost>(
    items: Vec<PlaylistItem>,
    target: &ConfigTarget,
    input: &str,
    pipe: &[TransformStage],
    plugins: &P,
    locked: Option<&HashMap<UUIDType, Arc<ItemOverride>>>,
) -> Result<(Vec<PlaylistGroup>, PipelineOutcome), PluginAbort> {
    let ctx = HookCtx::new(&target.name).with_input(input);
    run_stages(TransformBuffer::new(items, locked), target, pipe, plugins, &ctx, true).await
}

/// The stage loop of both async pipelines. Stage hooks run only when
/// `stage_hooks` is set; the processing filter's plugin terms are always
/// prepared right before the Filter stage, over the items as that stage sees
/// them.
async fn run_stages<P: PluginHost>(
    mut buffer: TransformBuffer<'_>,
    target: &ConfigTarget,
    pipe: &[TransformStage],
    plugins: &P,
    ctx: &HookCtx<'_>,
    stage_hooks: bool,
) -> Result<(Vec<PlaylistGroup>, PipelineOutcome), PluginAbort> {
    let mut outcome = PipelineOutcome::default();
    for &stage in pipe {
        if stage == TransformStage::Filter {
            buffer.items.append(&mut buffer.managed.before);
        }
        let (before, after) = stage_hook_pair(stage);
        if stage_hooks && plugins.wants(before, &target.name) {
            buffer.run_playlist_hook(plugins, before, ctx, &mut outcome.plugins).await?;
        }
        let filter_calls = if stage == TransformStage::Filter {
            buffer.prepare_filter_calls(target, plugins, ctx, &mut outcome.plugins).await
        } else {
            None
        };
        apply_stage(&mut buffer, &mut outcome, target, stage, filter_calls.as_ref());
        if stage_hooks && plugins.wants(after, &target.name) {
            buffer.run_playlist_hook(plugins, after, ctx, &mut outcome.plugins).await?;
        }
        // Inventory hooks see only the filtered provider view; injected channels enter afterwards.
        if stage == TransformStage::Filter {
            buffer.items.append(&mut buffer.managed.after);
        }
    }
    Ok((buffer.into_groups(), outcome))
}

/// The `(before, after)` plugin hooks around a transform stage, so the hooks
/// follow `execution_plan.transform_stages` whatever order the target uses.
const fn stage_hook_pair(stage: TransformStage) -> (PluginHook, PluginHook) {
    match stage {
        TransformStage::Filter => (PluginHook::BeforeFilter, PluginHook::AfterFilter),
        TransformStage::Rename => (PluginHook::BeforeRename, PluginHook::AfterRename),
        TransformStage::Map => (PluginHook::BeforeMap, PluginHook::AfterMap),
    }
}

/// The stage pipeline for already-grouped items, such as resolved series
/// episodes. Deliberately hook-free and synchronous: stage hooks fire once per
/// input in [`execute_pipeline_on_items`], not again for every episode list.
pub(crate) fn execute_pipeline_on_groups(
    groups: Vec<PlaylistGroup>,
    target: &ConfigTarget,
    pipe: &[TransformStage],
    locked: Option<&HashMap<UUIDType, Arc<ItemOverride>>>,
) -> (Vec<PlaylistGroup>, PipelineOutcome) {
    if pipe.is_empty() {
        return (groups, PipelineOutcome::default());
    }
    let mut buffer = TransformBuffer::new(groups.into_iter().flat_map(|group| group.channels).collect(), locked);
    let mut outcome = PipelineOutcome::default();
    for &stage in pipe {
        apply_stage(&mut buffer, &mut outcome, target, stage, None);
    }
    (buffer.into_groups(), outcome)
}

/// [`execute_pipeline_on_groups`] for a caller that has the plugin host, such
/// as series-episode resolution. Still no stage hooks, but the processing
/// filter's `plugin.<id>.<fn>(…)` terms get real decisions; through the sync
/// variant they answer `false`, and an `AND` term would drop every episode.
/// Filter terms are fail-open, so this cannot abort.
pub(crate) async fn execute_pipeline_on_groups_with_filter_calls<P: PluginHost>(
    groups: Vec<PlaylistGroup>,
    target: &ConfigTarget,
    input: &str,
    pipe: &[TransformStage],
    plugins: &P,
    locked: Option<&HashMap<UUIDType, Arc<ItemOverride>>>,
) -> (Vec<PlaylistGroup>, PipelineOutcome) {
    let has_plugin_terms =
        target.filter.processing.as_ref().is_some_and(|filter| filter.plugin_calls().next().is_some());
    if !has_plugin_terms {
        return execute_pipeline_on_groups(groups, target, pipe, locked);
    }
    let buffer = TransformBuffer::new(groups.into_iter().flat_map(|group| group.channels).collect(), locked);
    let ctx = HookCtx::new(&target.name).with_input(input);
    match run_stages(buffer, target, pipe, plugins, &ctx, false).await {
        Ok(result) => result,
        Err(_) => unreachable!("only stage hooks can abort, and none run here"),
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_pipe<'a, P: PluginHost>(
    target: &ConfigTarget,
    pipe: &ProcessingPipe,
    fpl: &mut FetchedPlaylist<'a>,
    duplicates: &mut HashSet<UUIDType>,
    consume_source: bool,
    bouquet_filter: Option<&tuliprox_core::model::TargetBouquetFilter>,
    plugins: &P,
    overrides: Option<&TargetOverrideSet>,
) -> Result<(FetchedPlaylist<'a>, PipelineOutcome), TuliproxError> {
    execute_pipe_with_insertions(
        target,
        pipe,
        fpl,
        duplicates,
        consume_source,
        bouquet_filter,
        plugins,
        overrides,
        ManagedStageItems::default(),
        &ImdbRatingRuntime::default(),
    )
    .await
}

fn is_hidden_item(item: &PlaylistItem, hidden_uuids: &std::collections::HashSet<UUIDType>) -> bool {
    !hidden_uuids.is_empty() && resolve_item_uuid(item).is_some_and(|uuid| hidden_uuids.contains(&uuid))
}

/// Splits the hidden survivors out of the pipeline groups. Hidden
/// items ride the one real pipeline run (in their original batch
/// and at their managed insertion points, with hooks firing once),
/// and this partition is the evidence that they would have been
/// published without the hide. Item uuids are minted at ingest and
/// never regenerated by a stage, so membership stays stable
/// through rename and mapping.
fn with_hidden_descendants(
    mut hidden_uuids: std::collections::HashSet<UUIDType>,
    mapping: Option<&MappingStageOutcome>,
) -> std::collections::HashSet<UUIDType> {
    if hidden_uuids.is_empty() {
        return hidden_uuids;
    }
    // Emission order lists a parent before the rows its own rows
    // emit, so one pass follows chains.
    for (source, emitted) in mapping.map_or(&[][..], |outcome| outcome.virtual_origins.as_slice()) {
        if hidden_uuids.contains(source) {
            hidden_uuids.insert(*emitted);
        }
    }
    hidden_uuids
}

fn partition_hidden_eligible(
    groups: &mut Vec<PlaylistGroup>,
    hidden_uuids: &std::collections::HashSet<UUIDType>,
) -> (Vec<PlaylistItem>, Vec<PlaylistGroup>, ClusterFlags) {
    let mut eligible: Vec<PlaylistItem> = Vec::new();
    let mut eligible_groups: Vec<PlaylistGroup> = Vec::new();
    let mut clusters = ClusterFlags::empty();
    if hidden_uuids.is_empty() {
        return (eligible, eligible_groups, clusters);
    }
    for group in groups.iter_mut() {
        let channels = std::mem::take(&mut group.channels);
        let mut visible: Vec<PlaylistItem> = Vec::with_capacity(channels.len());
        let mut hidden_channels: Vec<PlaylistItem> = Vec::new();
        for item in channels {
            if is_hidden_item(&item, hidden_uuids) {
                clusters.insert(cluster_flag(item.header.xtream_cluster));
                eligible.push(item.clone());
                hidden_channels.push(item);
            } else {
                visible.push(item);
            }
        }
        group.channels = visible;
        if !hidden_channels.is_empty() {
            eligible_groups.push(PlaylistGroup {
                id: group.id,
                title: group.title.clone(),
                xtream_cluster: group.xtream_cluster,
                channels: hidden_channels,
            });
        }
    }
    groups.retain(|group| !group.channels.is_empty());
    (eligible, eligible_groups, clusters)
}

/// Applies the input override set to the source items and to the
/// target-managed before/after vectors (they enter the buffer after
/// the source pass). Returns applied and ambiguous counts, the
/// hidden uuids of both vectors, and the number of hidden items
/// over both vectors (duplicate uuids count per item). Hidden
/// items stay in their vectors: they ride the pipeline and are
/// partitioned out of its groups afterwards.
fn apply_input_overrides(
    items: &mut [PlaylistItem],
    managed: &mut ManagedStageItems,
    overrides: Option<&TargetOverrideSet>,
    input_name: &str,
) -> (usize, usize, std::collections::HashSet<UUIDType>, usize) {
    let Some(set) = overrides.filter(|set| set.has_overrides_for(input_name)) else {
        return (0, 0, std::collections::HashSet::new(), 0);
    };
    let outcome = apply_overrides(items, set);
    set.target_locked.lock().extend(outcome.target_locked);
    set.record_ambiguous_keys(outcome.ambiguous.len());
    let mut hidden = outcome.hidden_uuids;
    let (managed_applied, managed_ambiguous) = apply_managed_overrides(managed, set, &mut hidden);
    // Count hidden items, not unique uuids: duplicate playlist
    // lines sharing one uuid are hidden per item.
    let is_hidden = |item: &PlaylistItem| resolve_item_uuid(item).is_some_and(|uuid| hidden.contains(&uuid));
    let hidden_items = items.iter().filter(|item| is_hidden(item)).count()
        + managed.before.iter().chain(&managed.after).filter(|item| is_hidden(item)).count();
    (outcome.applied + managed_applied, outcome.ambiguous.len() + managed_ambiguous, hidden, hidden_items)
}

/// Applies the override set to the target-managed before/after
/// vectors and collects their hidden uuids. Returns the applied
/// and ambiguous counts for the caller's totals.
fn apply_managed_overrides(
    managed: &mut ManagedStageItems,
    set: &TargetOverrideSet,
    hidden: &mut std::collections::HashSet<UUIDType>,
) -> (usize, usize) {
    let mut applied = 0usize;
    let mut ambiguous = 0usize;
    for managed_items in [&mut managed.before, &mut managed.after] {
        let outcome = apply_overrides(managed_items, set);
        set.target_locked.lock().extend(outcome.target_locked);
        set.record_ambiguous_keys(outcome.ambiguous.len());
        applied += outcome.applied;
        ambiguous += outcome.ambiguous.len();
        hidden.extend(outcome.hidden_uuids);
    }
    (applied, ambiguous)
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
pub(crate) async fn execute_pipe_with_insertions<'a, P: PluginHost>(
    target: &ConfigTarget,
    pipe: &ProcessingPipe,
    fpl: &mut FetchedPlaylist<'a>,
    duplicates: &mut HashSet<UUIDType>,
    consume_source: bool,
    bouquet_filter: Option<&tuliprox_core::model::TargetBouquetFilter>,
    plugins: &P,
    overrides: Option<&TargetOverrideSet>,
    mut managed: ManagedStageItems,
    imdb: &ImdbRatingRuntime,
) -> Result<(FetchedPlaylist<'a>, PipelineOutcome), TuliproxError> {
    let target_managed_epg = std::mem::take(&mut managed.epg);
    let mut source = if consume_source {
        if fpl.is_memory() {
            MemoryPlaylistSource::new(fpl.source.take_groups()).into_source()
        } else {
            std::mem::replace(&mut fpl.source, MemoryPlaylistSource::default().into_source())
        }
    } else {
        fpl.clone_source()?
    };

    let is_memory = source.is_memory();
    let is_m3u = fpl.input.input_type.is_m3u();
    let pre_transform_dedup_enabled = target.execution_plan.pre_transform_identity_dedup;
    if !is_memory && pre_transform_dedup_enabled {
        warn!(
            "Target '{}' input '{}': pre_transform_identity_dedup has no effect for disk-based playlist sources",
            target.name, fpl.input.name
        );
    }
    // Memory sources dedup here; disk sources cannot, because persisted B+Tree
    // leaves are read-only at the pipeline boundary. Cross-input dedup for disk
    // sources runs later in `deduplicate_playlist` during target finalization.
    let deduplicate_memory = is_memory && pre_transform_dedup_enabled;
    let mut rejected = 0usize;
    let mut duplicates_removed = 0usize;

    let mut items: Vec<PlaylistItem> = source.into_items().collect();
    let total_items = items.len();

    let managed_total = managed.before.len() + managed.after.len();
    let (applied_count, ambiguous_count, hidden_uuids, hidden_carried_items) =
        apply_input_overrides(&mut items, &mut managed, overrides, fpl.input.name.as_ref());
    let hidden_count = hidden_carried_items;
    // Hidden managed items ride their insertion points below; only
    // a visible managed item keeps the input from counting as
    // hidden-all once the partition removes the hidden survivors.
    let managed_empty_after_hidden =
        managed.before.iter().chain(managed.after.iter()).all(|item| is_hidden_item(item, &hidden_uuids));
    // Managed insertions already passed the bouquet gate in
    // reconcile_target_managed, before overrides moved any group.
    // Visible managed items publish in their overridden group, so
    // hidden ones ride the same pipeline and are partitioned out
    // below instead of being gated a second time here.

    items.retain_mut(|item| {
        // Hidden items ride the pipeline like visible ones and are
        // partitioned out of the groups afterwards, so eligibility
        // sees the original batch. They still pass the bouquet
        // gate, but they never claim a dedup slot: a visible
        // duplicate later in the batch keeps its place.
        if is_hidden_item(item, &hidden_uuids) {
            return bouquet_filter.is_none_or(|filter| filter.allows(item.header.xtream_cluster, &item.header.group));
        }
        if bouquet_filter.is_some_and(|filter| !filter.allows(item.header.xtream_cluster, &item.header.group)) {
            rejected += 1;
            return false;
        }
        if deduplicate_memory && !duplicates.insert(item.get_uuid()) {
            duplicates_removed += 1;
            return false;
        }
        // Local audio keeps its file url in `input_url`: the target music
        // catalog derives track ids from it after mapping may rewrite `url`.
        if is_m3u || item.header.item_type.is_audio() {
            item.header.freeze_input_url();
        }
        if is_memory {
            item.header.freeze_input_stream_id();
        }
        true
    });

    if applied_count > 0 || ambiguous_count > 0 {
        debug!(
            "Target '{}' input '{}': applied {} override(s), {} ambiguous item(s)",
            target.name, fpl.input.name, applied_count, ambiguous_count
        );
    }
    if hidden_count > 0 {
        debug!(
            "Target '{}' input '{}': {} hidden item(s) ride the pipeline",
            target.name, fpl.input.name, hidden_count
        );
    }
    if rejected > 0 {
        debug!(
            "Target '{}' bouquet prefilter for input '{}': rejected {}/{} items",
            target.name, fpl.input.name, rejected, total_items
        );
    }
    if duplicates_removed > 0 {
        debug!(
            "Target '{}' input '{}': pre-transform dedup removed {} duplicate items",
            target.name, fpl.input.name, duplicates_removed
        );
    }

    // The `Rating` and `Votes` filters read these, and `replace_rating` publishes them,
    // so every target gets them before its filter stage, filtered or not.
    // The table is opened here, on the first batch that actually needs it.
    imdb.ensure_open(&items).await;
    imdb.apply(&mut items);

    // Owned copy: a lock guard must not be held across the plugin hooks' await points.
    let locked_owned = overrides.map(|set| set.target_locked().clone());
    let result = if managed.is_empty() {
        execute_pipeline_on_items(items, target, &fpl.input.name, pipe, plugins, locked_owned.as_ref()).await
    } else {
        let mut buffer = TransformBuffer::new(items, locked_owned.as_ref());
        buffer.managed = managed;
        run_stages(buffer, target, pipe, plugins, &HookCtx::new(&target.name).with_input(&fpl.input.name), true).await
    };
    let (mut groups, mut outcome) = result.map_err(|abort| TuliproxError::Plugin(abort.to_string()))?;
    // Rows a hidden item emitted while mapping (favourites) carry
    // their own uuid; they leave with their source.
    let hidden_uuids = with_hidden_descendants(hidden_uuids, outcome.mapping.as_ref());
    if let Some(mapping) = outcome.mapping.as_mut() {
        mapping.virtual_origins = Vec::new();
    }
    let (hidden_eligible_items, hidden_eligible_groups, eligible_hidden_clusters) =
        partition_hidden_eligible(&mut groups, &hidden_uuids);
    let hidden_eligible_removed = hidden_eligible_items.len();
    let carried_items = total_items + managed_total;
    outcome.hidden_all = carried_items > 0 && hidden_carried_items == carried_items && managed_empty_after_hidden;
    outcome.hidden_removed = hidden_count;
    outcome.hidden_eligible_removed = hidden_eligible_removed;
    outcome.hidden_eligible_items = hidden_eligible_items;
    outcome.hidden_eligible_groups = hidden_eligible_groups;
    outcome.hidden_empty_clusters = eligible_hidden_clusters;
    let new_fpl = FetchedPlaylist {
        input: fpl.input,
        source: MemoryPlaylistSource::new(groups).into_source(),
        epg: fpl.epg.clone(),
        // The input-level list stays shared; the target-level list moves into this run's slice.
        managed_epg: crate::fetched_playlist::ManagedEpg {
            input: fpl.managed_epg.input.clone(),
            target: target_managed_epg,
        },
    };
    Ok((new_fpl, outcome))
}

// This method is needed, because of duplicate group names in different inputs.
// We merge the same group names considering cluster together.
pub(crate) fn flatten_groups(playlistgroups: Vec<PlaylistGroup>) -> Vec<PlaylistGroup> {
    let upper_bound = playlistgroups.len();
    let mut sort_order: Vec<PlaylistGroup> = Vec::with_capacity(upper_bound);
    let mut idx: usize = 0;
    let mut group_map: HashMap<CategoryKey, usize> = HashMap::with_capacity(upper_bound);
    for group in playlistgroups {
        let normalized_title: Arc<str> = shared::utils::deunicode_string(&group.title).to_lowercase().intern();
        let key = (group.xtream_cluster, normalized_title);
        match group_map.entry(key) {
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(idx);
                idx += 1;
                sort_order.push(group);
            }
            std::collections::hash_map::Entry::Occupied(o) => {
                if let Some(pl_group) = sort_order.get_mut(*o.get()) {
                    pl_group.channels.extend(group.channels);
                }
            }
        }
    }
    sort_order
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_aggregate_stays_true_only_when_every_input_is_all_hidden() {
        let all_hidden = |hidden_all: bool| PipelineOutcome { hidden_all, ..PipelineOutcome::default() };
        let mut aggregate = PipelineOutcome::hidden_aggregate();
        aggregate.merge(all_hidden(true));
        assert!(aggregate.hidden_all, "one all-hidden input keeps the aggregate true");
        aggregate.merge(all_hidden(true));
        assert!(aggregate.hidden_all, "a second all-hidden input keeps the aggregate true");
        aggregate.merge(all_hidden(false));
        assert!(!aggregate.hidden_all, "one input with visible items clears the aggregate");
    }
}
