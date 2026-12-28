#![allow(clippy::wildcard_imports)]
use super::*;
use shared::{
    foundation::{NoPluginCalls, PluginCallBatch, PluginCallDecisions},
    model::{
        archive_info, GroupCount, HookCtx, ItemOverride, PlaylistEntry, PluginAbort, PluginHook, PluginHost,
        PluginRunReport,
    },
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

/// Affected channels kept for the catch-up loss list. Losses past the
/// cap still count in the totals but leave no row.
pub(crate) const CATCHUP_LOSS_LIST_LIMIT: usize = 500;

/// Whether a live item currently advertises catch-up, by the same rule
/// the published output uses.
pub(crate) fn live_item_has_catchup(item: &PlaylistItem) -> bool {
    item.header.xtream_cluster == XtreamCluster::Live
        && archive_info(item.header.additional_properties.as_ref(), item.header.time_shift.as_ref()).0
}

/// Channels left after one stage. The inputs of a target run one after another, so an input that
/// is already mapped must not lower the filter count of the next one.
#[derive(Default)]
struct StageCount {
    earlier_inputs: usize,
    current: Option<usize>,
}

impl StageCount {
    /// `left` counts when the stage did not run for the current input.
    fn total(&self, left: usize) -> usize { self.earlier_inputs + self.current.unwrap_or(left) }

    fn close_input(&mut self, left: usize) {
        self.earlier_inputs = self.total(left);
        self.current = None;
    }
}

/// Catch-up losses of one target run, counted inside the passes that
/// already visit the items: the pre-pipe gate, each transform stage at
/// its border in the configured processing order, and later the failover merge and the persist filter. Inactive until
/// the first catch-up item is seen, so targets without catch-up pay no
/// per-stage checks beyond the input gate.
#[derive(Default)]
pub(crate) struct CatchupLossTracker {
    active: bool,
    input: usize,
    survivors: usize,
    /// Survivors of the inputs before the current one.
    earlier_survivors: usize,
    after_filter: StageCount,
    after_mapping: StageCount,
    merged_failover: usize,
    total_losses: usize,
    losses: Vec<CatchupLossRow>,
    by_reason: HashMap<String, usize>,
    hidden_uuids: HashSet<UUIDType>,
    /// Favourite rows added during processing. They never entered at the input, so losing one is no loss.
    copies: HashSet<UUIDType>,
}

struct CountedChannel {
    uuid: UUIDType,
    name: Arc<str>,
    group: Arc<str>,
    input: Arc<str>,
}

/// One live channel that had catch-up at the input and lost the channel or the catch-up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatchupLossRow {
    pub name: String,
    pub group: String,
    pub input: String,
    pub stage: String,
    pub reason: String,
}

/// The loss counters of one target run, ready for the analytics DTO.
pub struct CatchupLossSummary {
    pub input: usize,
    pub after_filter: usize,
    pub after_mapping: usize,
    pub merged_failover: usize,
    pub total: usize,
    pub truncated: usize,
    pub losses: Vec<CatchupLossRow>,
    pub by_reason: Vec<GroupCount>,
}

impl CatchupLossTracker {
    pub(crate) fn new() -> Self { Self::default() }

    pub(crate) fn is_active(&self) -> bool { self.active }

    /// Closes the counts of the previous input and starts the next one.
    pub(crate) fn begin_input(&mut self, hidden: HashSet<UUIDType>) {
        let left = self.current_left();
        self.after_filter.close_input(left);
        self.after_mapping.close_input(left);
        self.earlier_survivors = self.survivors;
        self.hidden_uuids = hidden;
    }

    /// The hidden channels of the last input are gone after its pipeline.
    pub(crate) fn end_inputs(&mut self) { self.hidden_uuids = HashSet::new(); }

    /// Whether losing this channel now would be a loss: it has catch-up and was counted at the input.
    pub(crate) fn counts(&self, item: &PlaylistItem) -> bool {
        self.active && live_item_has_catchup(item) && !self.is_hidden_item(item) && !self.is_copy(item)
    }

    fn is_copy(&self, item: &PlaylistItem) -> bool {
        // A favourite of a group channel gets a new uuid with the failover group; the group uuid tells it apart.
        item.header.failover_group_uuid.is_some_and(|group| group != item.header.uuid)
            || (!self.copies.is_empty() && resolve_item_uuid(item).is_some_and(|uuid| self.copies.contains(&uuid)))
    }

    pub(crate) fn note_copy(&mut self, uuid: UUIDType) {
        if self.active {
            self.copies.insert(uuid);
        }
    }

    fn is_hidden_item(&self, item: &PlaylistItem) -> bool {
        !self.hidden_uuids.is_empty() && resolve_item_uuid(item).is_some_and(|uuid| self.hidden_uuids.contains(&uuid))
    }

    /// Counts one item entering the pipeline. Only live items that
    /// carry catch-up right now enter the funnel. A hidden channel is
    /// lost right here, whatever the later stages would do with it.
    pub(crate) fn note_input_item(&mut self, item: &PlaylistItem) {
        if !live_item_has_catchup(item) {
            return;
        }
        self.active = true;
        self.input += 1;
        self.survivors += 1;
        if self.is_hidden_item(item) {
            self.record_loss_item(item, "hidden", "hidden_override");
        }
    }

    /// Counts an input channel whose catch-up an override switched off.
    fn note_input_without_catchup(&mut self, item: &PlaylistItem) {
        self.active = true;
        self.input += 1;
        self.survivors += 1;
        self.record_loss_item(item, "override", "catchup_removed_by_override");
    }

    /// Visible channels of the current input that still have catch-up.
    fn current_left(&self) -> usize { self.survivors.saturating_sub(self.earlier_survivors) }

    pub(crate) fn snapshot_after_filter(&mut self) { self.after_filter.current = Some(self.current_left()); }

    pub(crate) fn snapshot_after_mapping(&mut self) { self.after_mapping.current = Some(self.current_left()); }

    pub(crate) fn record_loss_item(&mut self, item: &PlaylistItem, stage: &str, reason: &str) {
        self.record_loss_fields(&item.header.name, &item.header.group, &item.header.input_name, stage, reason);
    }

    pub(crate) fn record_loss_fields(&mut self, name: &str, group: &str, input: &str, stage: &str, reason: &str) {
        self.count_loss(stage, reason);
        if self.losses.len() < CATCHUP_LOSS_LIST_LIMIT {
            self.losses.push(Self::loss_row(name, group, input, stage, reason));
        }
    }

    fn count_loss(&mut self, stage: &str, reason: &str) {
        self.survivors = self.survivors.saturating_sub(1);
        self.total_losses += 1;
        *self.by_reason.entry(format!("{stage}:{reason}")).or_default() += 1;
    }

    fn loss_row(name: &str, group: &str, input: &str, stage: &str, reason: &str) -> CatchupLossRow {
        CatchupLossRow {
            name: name.to_string(),
            group: group.to_string(),
            input: input.to_string(),
            stage: stage.to_string(),
            reason: reason.to_string(),
        }
    }

    fn record_deferred_loss_item(
        &mut self,
        deferred: &mut Vec<CatchupLossRow>,
        item: &PlaylistItem,
        stage: &str,
        reason: &str,
    ) {
        self.count_loss(stage, reason);
        if deferred.len() < CATCHUP_LOSS_LIST_LIMIT {
            deferred.push(Self::loss_row(
                &item.header.name,
                &item.header.group,
                &item.header.input_name,
                stage,
                reason,
            ));
        }
    }

    fn append_deferred_loss_rows(&mut self, deferred: Vec<CatchupLossRow>) {
        for row in deferred {
            if self.losses.len() >= CATCHUP_LOSS_LIST_LIMIT {
                break;
            }
            self.losses.push(row);
        }
    }

    /// The counted channels a plugin hook is about to see.
    fn channels_with_catchup(&self, items: &[PlaylistItem]) -> Vec<CountedChannel> {
        if !self.active {
            return Vec::new();
        }
        items
            .iter()
            .filter(|item| self.counts(item))
            .filter_map(|item| {
                Some(CountedChannel {
                    uuid: resolve_item_uuid(item)?,
                    name: Arc::clone(&item.header.name),
                    group: Arc::clone(&item.header.group),
                    input: Arc::clone(&item.header.input_name),
                })
            })
            .collect()
    }

    /// Records the channels a plugin hook removed or left without catch-up.
    fn record_plugin_losses(&mut self, before: Vec<CountedChannel>, items: &[PlaylistItem]) {
        if before.is_empty() {
            return;
        }
        // Counted, not only present: several lines can share one uuid.
        let mut left: HashMap<UUIDType, usize> = HashMap::new();
        for uuid in items.iter().filter(|item| live_item_has_catchup(item)).filter_map(resolve_item_uuid) {
            *left.entry(uuid).or_default() += 1;
        }
        for channel in before {
            match left.get_mut(&channel.uuid) {
                Some(count) if *count > 0 => *count -= 1,
                _ => {
                    self.record_loss_fields(
                        &channel.name,
                        &channel.group,
                        &channel.input,
                        "plugin",
                        "removed_by_plugin",
                    );
                }
            }
        }
    }

    /// Failover grouping folds members into one published channel.
    /// That is a merge, not a loss, so it only shrinks the funnel.
    pub(crate) fn record_failover_merge(&mut self, merged: usize) {
        self.survivors = self.survivors.saturating_sub(merged);
        self.merged_failover += merged;
    }

    pub(crate) fn summary(&self) -> CatchupLossSummary {
        let mut by_reason: Vec<GroupCount> =
            self.by_reason.iter().map(|(name, count)| GroupCount { name: name.clone(), count: *count }).collect();
        by_reason.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.name.cmp(&b.name)));
        CatchupLossSummary {
            input: self.input,
            after_filter: self.after_filter.total(self.current_left()),
            after_mapping: self.after_mapping.total(self.current_left()),
            merged_failover: self.merged_failover,
            total: self.total_losses,
            truncated: self.total_losses.saturating_sub(self.losses.len()),
            losses: self.losses.clone(),
            by_reason,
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

/// The result of running one compiled mapping on one channel.
pub struct ChannelMappingOutcome {
    /// `None` only when a Rhai script overwrote the reserved `item` variable. The item cannot be
    /// recovered in that case, so the channel is discarded instead of reappearing unmodified.
    pub channel: Option<PlaylistItem>,
    pub virtual_items: Vec<PlaylistItem>,
    pub matched_rules: usize,
    pub changed_fields: HashSet<String>,
    pub diagnostics: Vec<String>,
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

/// Runs one compiled mapping on one channel and reports the matched rules,
/// the changed fields, the added virtual channels, and the diagnostics.
/// This is the entry point the live pipeline and the mapping test preview
/// share, so a preview always shows the behaviour a save would publish.
pub fn map_channel(mut channel: PlaylistItem, mapping: &CompiledMapping) -> ChannelMappingOutcome {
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
    map_playlist_at_stage_with_loss_tracker(source, target, stage, duplicates, None)
}

pub(crate) fn map_playlist_at_stage_with_loss_tracker(
    source: &mut PlaylistSource,
    target: &ConfigTarget,
    stage: MappingStage,
    duplicates: Option<&mut HashSet<UUIDType>>,
    catchup_loss: Option<&mut CatchupLossTracker>,
) -> Option<Vec<PlaylistGroup>> {
    let mapping_binding = target.mapping.load();
    let mappings = mapping_binding.as_ref()?;
    if mappings.for_stage(stage).is_empty() {
        return None;
    }
    let items = source.into_items().collect::<Vec<_>>();
    let (mapped_items, _outcome) = map_items_with_mappings_at_stage(items, mappings, stage, duplicates, catchup_loss);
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
    catchup_loss: Option<&mut CatchupLossTracker>,
) -> Option<(Vec<PlaylistItem>, MappingStageOutcome)> {
    let mapping_binding = target.mapping.load();
    let mappings = mapping_binding.as_ref()?;
    (!mappings.for_stage(stage).is_empty())
        .then(|| map_items_with_mappings_at_stage(mapped_items, mappings, stage, duplicates, catchup_loss))
}

fn mapping_stage_label(stage: MappingStage) -> &'static str {
    match stage {
        MappingStage::Processing => "mapping",
        MappingStage::AfterEpg => "after_epg_mapping",
    }
}

fn map_items_with_mappings_at_stage(
    mut mapped_items: Vec<PlaylistItem>,
    mappings: &tuliprox_core::model::CompiledTargetMappings,
    stage: MappingStage,
    duplicates: Option<&mut HashSet<UUIDType>>,
    mut catchup_loss: Option<&mut CatchupLossTracker>,
) -> (Vec<PlaylistItem>, MappingStageOutcome) {
    let stage_label = mapping_stage_label(stage);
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
            let had_catchup = catchup_loss.as_deref().is_some_and(|tracker| tracker.counts(&channel));
            let lost_fields = had_catchup.then(|| {
                (
                    Arc::clone(&channel.header.name),
                    Arc::clone(&channel.header.group),
                    Arc::clone(&channel.header.input_name),
                )
            });
            let outcome = map_channel(channel, mapping);
            stage_outcome.record(&mapping.id, &outcome);
            if let Some(source) = source {
                stage_outcome.virtual_origins.extend(
                    outcome.virtual_items.iter().filter_map(resolve_item_uuid).map(|emitted| (source, emitted)),
                );
            }
            if let Some(channel) = outcome.channel {
                if had_catchup && !live_item_has_catchup(&channel) {
                    if let Some(tracker) = catchup_loss.as_deref_mut() {
                        tracker.record_loss_item(&channel, stage_label, "catchup_removed_by_mapping");
                    }
                }
                next_items.push(channel);
            } else if let (Some(tracker), Some((name, group, input))) =
                (catchup_loss.as_deref_mut(), lost_fields.as_ref())
            {
                tracker.record_loss_fields(name, group, input, stage_label, "removed_by_mapping");
            }
            if let Some(tracker) = catchup_loss.as_deref_mut() {
                for uuid in outcome.virtual_items.iter().filter_map(resolve_item_uuid) {
                    tracker.note_copy(uuid);
                }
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
    group_items(items, GroupingPolicy::ExactSequential)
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

/// Drops the items the processing filter rejects and counts them in `outcome`.
fn filter_items<D: PluginCallDecisions>(
    items: &mut Vec<PlaylistItem>,
    target: &ConfigTarget,
    decisions: &D,
    mut catchup_loss: Option<&mut CatchupLossTracker>,
    mut deferred_losses: Option<&mut Vec<CatchupLossRow>>,
    outcome: &mut FilterOutcome,
) {
    let mut index = 0;
    items.retain(|item| {
        let provider = ValueProvider { pli: item, match_as_ascii: false };
        let keep =
            target.filter.processing.as_ref().is_none_or(|filter| filter.filter_with(&provider, decisions, index));
        index += 1;
        if !keep {
            if let Some(tracker) = catchup_loss.as_deref_mut() {
                if tracker.counts(item) {
                    if let Some(deferred) = deferred_losses.as_deref_mut() {
                        tracker.record_deferred_loss_item(deferred, item, "filter", "removed_by_filter");
                    } else {
                        tracker.record_loss_item(item, "filter", "removed_by_filter");
                    }
                }
            }
        }
        outcome.record(keep)
    });
}

/// Items read and filtered at once when the filter can run while reading.
const FILTER_CHUNK_ITEMS: usize = 4096;

/// Whether the filter decides on each item alone and is the first thing to see the items. Rejected
/// items then never have to be in memory together.
fn filters_while_reading<P: PluginHost>(
    target: &ConfigTarget,
    pipe: &[TransformStage],
    plugins: &P,
    managed: &ManagedStageItems,
) -> bool {
    pipe.first() == Some(&TransformStage::Filter)
        && target.filter.processing.as_ref().is_some_and(|filter| filter.plugin_calls().next().is_none())
        && managed.before.is_empty()
        && !plugins.wants(PluginHook::BeforeFilter, &target.name)
}

pub(crate) struct TransformBuffer<'a> {
    pub(crate) items: Vec<PlaylistItem>,
    pub(crate) grouping: GroupingPolicy,
    pub(crate) managed: ManagedStageItems,
    pub(crate) locked: Option<&'a HashMap<UUIDType, Arc<ItemOverride>>>,
    pub(crate) catchup_loss: Option<&'a mut CatchupLossTracker>,
    /// Set when the items already passed the filter while they were read.
    pub(crate) prefiltered: Option<FilterOutcome>,
}

impl<'a> TransformBuffer<'a> {
    pub(crate) fn new(items: Vec<PlaylistItem>, locked: Option<&'a HashMap<UUIDType, Arc<ItemOverride>>>) -> Self {
        Self {
            items,
            grouping: GroupingPolicy::ExactCategory,
            locked,
            managed: ManagedStageItems::default(),
            catchup_loss: None,
            prefiltered: None,
        }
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
        if let Some(prefiltered) = self.prefiltered.take() {
            outcome = prefiltered;
        } else {
            filter_items(&mut self.items, target, decisions, self.catchup_loss.as_deref_mut(), None, &mut outcome);
        }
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
        let (items, outcome) = map_items_at_stage(items, target, stage, None, self.catchup_loss.as_deref_mut())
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

    /// Brings the items of each group together, groups in order of their first item. Items move
    /// within the buffer, because a second buffer would double the memory of a large playlist.
    pub(crate) fn reorder_for_grouping(&mut self) {
        let mut groups = GroupPositions::new(self.grouping);
        let positions: Vec<usize> = self.items.iter().map(|item| groups.position(item)).collect();
        if positions.is_sorted() {
            return;
        }
        let mut order: Vec<usize> = (0..self.items.len()).collect();
        order.sort_by_key(|&index| positions[index]);
        apply_order(&mut self.items, order);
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
        let before = self.catchup_loss.as_deref().map(|tracker| tracker.channels_with_catchup(&self.items));
        plugins.on_stage(hook, ctx, &mut self.items, &mut run).await?;
        if let (Some(tracker), Some(before)) = (self.catchup_loss.as_deref_mut(), before) {
            tracker.record_plugin_losses(before, &self.items);
        }
        if run.hooks.iter().any(|stats| stats.modified > 0) {
            self.reorder_for_grouping();
        }
        report.merge(run);
        Ok(())
    }
}

/// Numbers the groups of a playlist in order of their first item. Titles repeat for every item of a
/// group, so each spelling is normalized once.
struct GroupPositions {
    policy: GroupingPolicy,
    by_title: HashMap<CategoryKey, usize>,
    by_key: HashMap<CategoryKey, usize>,
}

impl GroupPositions {
    fn new(policy: GroupingPolicy) -> Self { Self { policy, by_title: HashMap::new(), by_key: HashMap::new() } }

    fn position(&mut self, item: &PlaylistItem) -> usize {
        let cluster = item.header.xtream_cluster;
        let title = (cluster, Arc::clone(&item.header.group));
        if let Some(position) = self.by_title.get(&title) {
            return *position;
        }
        let key = match self.policy {
            GroupingPolicy::NormalizedCategory => {
                (cluster, shared::utils::deunicode_string(&title.1).to_lowercase().intern())
            }
            GroupingPolicy::ExactCategory | GroupingPolicy::ExactSequential => title.clone(),
        };
        let next = self.by_key.len();
        let position = *self.by_key.entry(key).or_insert(next);
        self.by_title.insert(title, position);
        position
    }
}

/// Moves `items[order[n]]` to position `n`. `order` must be a permutation of all indexes.
fn apply_order<T>(items: &mut [T], mut order: Vec<usize>) {
    for start in 0..order.len() {
        let mut current = start;
        loop {
            let source = std::mem::replace(&mut order[current], current);
            if source == start {
                break;
            }
            items.swap(current, source);
            current = source;
        }
    }
}

pub(crate) fn group_items(items: Vec<PlaylistItem>, policy: GroupingPolicy) -> Vec<PlaylistGroup> {
    let mut positions = GroupPositions::new(policy);
    let mut groups: Vec<PlaylistGroup> = Vec::new();
    for item in items {
        let position = positions.position(&item);
        if position == groups.len() {
            let id = match policy {
                GroupingPolicy::ExactSequential => u32::try_from(position + 1).unwrap_or(u32::MAX),
                GroupingPolicy::NormalizedCategory | GroupingPolicy::ExactCategory => item.header.category_id,
            };
            groups.push(PlaylistGroup {
                id,
                title: Arc::clone(&item.header.group),
                channels: Vec::new(),
                xtream_cluster: item.header.xtream_cluster,
            });
        }
        groups[position].channels.push(item);
    }
    groups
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
            if let Some(tracker) = buffer.catchup_loss.as_deref_mut() {
                tracker.snapshot_after_filter();
            }
        }
        TransformStage::Rename => {
            outcome.rename = buffer.apply_rename(target);
            buffer.reapply_locked();
        }
        TransformStage::Map => {
            outcome.mapping = buffer.apply_mapping(target, MappingStage::Processing);
            buffer.reapply_locked();
            if let Some(tracker) = buffer.catchup_loss.as_deref_mut() {
                tracker.snapshot_after_mapping();
            }
        }
    }
}

#[cfg(test)]
pub(crate) async fn execute_pipeline_on_items<P: PluginHost>(
    items: Vec<PlaylistItem>,
    target: &ConfigTarget,
    input: &str,
    pipe: &[TransformStage],
    plugins: &P,
    locked: Option<&HashMap<UUIDType, Arc<ItemOverride>>>,
) -> Result<(Vec<PlaylistGroup>, PipelineOutcome), PluginAbort> {
    execute_pipeline_on_items_with_loss_tracker(items, target, input, pipe, plugins, locked, None).await
}

#[cfg(test)]
/// Runs the target's transform stages over one input's items, awaiting plugin
/// stage hooks between them.
///
/// The stages themselves stay synchronous; only the loop is async. With
/// [`NoPlugins`] `wants` is constant `false`, so no hook future is ever built.
///
/// Catch-up losses are counted at the stage borders. The caller counts the input items first.
pub(crate) async fn execute_pipeline_on_items_with_loss_tracker<P: PluginHost>(
    items: Vec<PlaylistItem>,
    target: &ConfigTarget,
    input: &str,
    pipe: &[TransformStage],
    plugins: &P,
    locked: Option<&HashMap<UUIDType, Arc<ItemOverride>>>,
    catchup_loss: Option<&mut CatchupLossTracker>,
) -> Result<(Vec<PlaylistGroup>, PipelineOutcome), PluginAbort> {
    let ctx = HookCtx::new(&target.name).with_input(input);
    let mut buffer = TransformBuffer::new(items, locked);
    buffer.catchup_loss = catchup_loss;
    run_stages(buffer, target, pipe, plugins, &ctx, true).await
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
            if let Some(tracker) = buffer.catchup_loss.as_deref_mut() {
                for item in &buffer.managed.before {
                    tracker.note_input_item(item);
                }
            }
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
            if stage == TransformStage::Map {
                if let Some(tracker) = buffer.catchup_loss.as_deref_mut() {
                    tracker.snapshot_after_mapping();
                }
            }
        }
        // Inventory hooks see only the filtered provider view; injected channels enter afterwards.
        if stage == TransformStage::Filter {
            if let Some(tracker) = buffer.catchup_loss.as_deref_mut() {
                for item in &buffer.managed.after {
                    tracker.note_input_item(item);
                }
                // Channels added behind the filter are part of what is left after it.
                tracker.snapshot_after_filter();
            }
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
/// input in [`execute_pipe_with_insertions_and_loss_tracker`], not again for every episode list.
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
    execute_pipe_with_insertions_and_loss_tracker(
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
        None,
    )
    .await
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_pipe_with_loss_tracker<'a, P: PluginHost>(
    target: &ConfigTarget,
    pipe: &ProcessingPipe,
    fpl: &mut FetchedPlaylist<'a>,
    duplicates: &mut HashSet<UUIDType>,
    consume_source: bool,
    bouquet_filter: Option<&tuliprox_core::model::TargetBouquetFilter>,
    plugins: &P,
    overrides: Option<&TargetOverrideSet>,
    catchup_loss: &mut CatchupLossTracker,
) -> Result<(FetchedPlaylist<'a>, PipelineOutcome), TuliproxError> {
    execute_pipe_with_insertions_and_loss_tracker(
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
        Some(catchup_loss),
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

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn execute_pipe_with_insertions<'a, P: PluginHost>(
    target: &ConfigTarget,
    pipe: &ProcessingPipe,
    fpl: &mut FetchedPlaylist<'a>,
    duplicates: &mut HashSet<UUIDType>,
    consume_source: bool,
    bouquet_filter: Option<&tuliprox_core::model::TargetBouquetFilter>,
    plugins: &P,
    overrides: Option<&TargetOverrideSet>,
    managed: ManagedStageItems,
    imdb: &ImdbRatingRuntime,
) -> Result<(FetchedPlaylist<'a>, PipelineOutcome), TuliproxError> {
    execute_pipe_with_insertions_and_loss_tracker(
        target,
        pipe,
        fpl,
        duplicates,
        consume_source,
        bouquet_filter,
        plugins,
        overrides,
        managed,
        imdb,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
#[allow(clippy::too_many_lines)]
pub(crate) async fn execute_pipe_with_insertions_and_loss_tracker<'a, P: PluginHost>(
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
    mut catchup_loss: Option<&mut CatchupLossTracker>,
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

    let has_overrides = overrides.is_some_and(|set| set.has_overrides_for(fpl.input.name.as_ref()));
    // Overrides look at all items of the input together.
    let filter_while_reading = !has_overrides && filters_while_reading(target, pipe, plugins, &managed);
    let chunk_items = if filter_while_reading { FILTER_CHUNK_ITEMS } else { usize::MAX };
    let mut source_items = source.into_items();
    let mut chunk: Vec<PlaylistItem> = source_items.by_ref().take(chunk_items).collect();
    let mut total_items = chunk.len();

    let managed_total = managed.before.len() + managed.after.len();
    // An override can switch the catch-up of a channel off, so remember which ones had it.
    let had_catchup_before_overrides: Vec<bool> = if catchup_loss.is_some() && has_overrides {
        chunk.iter().map(live_item_has_catchup).collect()
    } else {
        Vec::new()
    };
    let (applied_count, ambiguous_count, hidden_uuids, hidden_carried_items) =
        apply_input_overrides(&mut chunk, &mut managed, overrides, fpl.input.name.as_ref());
    if let Some(tracker) = catchup_loss.as_deref_mut() {
        tracker.begin_input(hidden_uuids.clone());
    }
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

    let mut had_catchup_before_overrides = had_catchup_before_overrides.into_iter();
    let mut prefiltered = filter_while_reading.then(FilterOutcome::default);
    let mut deferred_filter_losses = Vec::new();
    let mut items: Vec<PlaylistItem> = Vec::new();
    loop {
        chunk.retain_mut(|item| {
            let had_before = had_catchup_before_overrides.next().unwrap_or(false);
            let had_catchup = catchup_loss.is_some() && live_item_has_catchup(item);
            if had_catchup {
                if let Some(tracker) = catchup_loss.as_deref_mut() {
                    tracker.note_input_item(item);
                }
            } else if had_before {
                if let Some(tracker) = catchup_loss.as_deref_mut() {
                    tracker.note_input_without_catchup(item);
                }
            }
            // Hidden items ride the pipeline like visible ones and are
            // partitioned out of the groups afterwards, so eligibility
            // sees the original batch. They still pass the bouquet
            // gate, but they never claim a dedup slot: a visible
            // duplicate later in the batch keeps its place.
            if is_hidden_item(item, &hidden_uuids) {
                return bouquet_filter.is_none_or(|filter| filter.allows_item(&item.header));
            }
            if bouquet_filter.is_some_and(|filter| !filter.allows_item(&item.header)) {
                if had_catchup {
                    if let Some(tracker) = catchup_loss.as_deref_mut() {
                        tracker.record_loss_item(item, "bouquet", "bouquet_rejected");
                    }
                }
                rejected += 1;
                return false;
            }
            if deduplicate_memory && !duplicates.insert(item.get_uuid()) {
                if had_catchup {
                    if let Some(tracker) = catchup_loss.as_deref_mut() {
                        tracker.record_loss_item(item, "duplicate", "duplicate");
                    }
                }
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

        // The `Rating` and `Votes` filters read these, and `replace_rating` publishes them,
        // so every target gets them before its filter stage, filtered or not.
        // The table is opened here, on the first batch that actually needs it.
        imdb.ensure_open(&chunk).await;
        imdb.apply(&mut chunk);
        if let Some(outcome) = prefiltered.as_mut() {
            filter_items(
                &mut chunk,
                target,
                &NoPluginCalls,
                catchup_loss.as_deref_mut(),
                Some(&mut deferred_filter_losses),
                outcome,
            );
        }
        if items.is_empty() {
            items = chunk;
        } else {
            items.append(&mut chunk);
        }
        chunk = source_items.by_ref().take(chunk_items).collect();
        if chunk.is_empty() {
            break;
        }
        total_items += chunk.len();
    }
    drop(source_items);
    if let Some(tracker) = catchup_loss.as_deref_mut() {
        tracker.append_deferred_loss_rows(deferred_filter_losses);
    }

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

    // Owned copy: a lock guard must not be held across the plugin hooks' await points.
    let locked_owned = overrides.map(|set| set.target_locked().clone());
    let mut buffer = TransformBuffer::new(items, locked_owned.as_ref());
    buffer.managed = managed;
    buffer.catchup_loss = catchup_loss;
    buffer.prefiltered = prefiltered;
    let hook_ctx = HookCtx::new(&target.name).with_input(&fpl.input.name);
    let result = run_stages(buffer, target, pipe, plugins, &hook_ctx, true).await;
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
    use shared::model::PlaylistItemHeader;

    fn item(cluster: XtreamCluster, group: &str, name: &str) -> PlaylistItem {
        PlaylistItem {
            header: PlaylistItemHeader {
                group: group.intern(),
                name: name.into(),
                xtream_cluster: cluster,
                ..PlaylistItemHeader::default()
            },
        }
    }

    fn names(items: &[PlaylistItem]) -> Vec<&str> { items.iter().map(|item| item.header.name.as_ref()).collect() }

    #[test]
    fn reordering_joins_groups_and_keeps_the_item_order() {
        let items = || {
            vec![
                item(XtreamCluster::Live, "Sport", "a"),
                item(XtreamCluster::Live, "News", "b"),
                item(XtreamCluster::Video, "Sport", "c"),
                item(XtreamCluster::Live, "SPORT", "d"),
                item(XtreamCluster::Live, "News", "e"),
                item(XtreamCluster::Live, "Sport", "f"),
            ]
        };
        let mut buffer = TransformBuffer::new(items(), None);
        buffer.reorder_for_grouping();
        assert_eq!(names(&buffer.items), ["a", "f", "b", "e", "c", "d"]);

        let mut buffer = TransformBuffer::new(items(), None);
        buffer.normalize_filter_grouping();
        assert_eq!(names(&buffer.items), ["a", "d", "f", "b", "e", "c"]);
        let groups = buffer.into_groups();
        assert_eq!(groups.iter().map(|group| group.title.as_ref()).collect::<Vec<_>>(), ["Sport", "News", "Sport"]);
        assert_eq!(names(&groups[0].channels), ["a", "d", "f"]);
    }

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
