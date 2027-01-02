//! Capture step for generated EPG sources.
//!
//! Runs per input slice after real/managed EPG assignment and target override
//! reapply, before `AfterEpg` mappings. Only compact `GuidePlan` entries stay
//! in memory; programmes are expanded when the target guide is written.

use crate::{
    fetched_playlist::FetchedPlaylist,
    processor::{
        epg::{is_live_epg_item, referenced_live_epg_ids_from_groups},
        playlist::resolve_item_uuid,
    },
};
use log::{debug, info, warn};
use shared::{
    foundation::ValueProvider,
    model::{
        EpgNameFieldDto, FieldDelta, ItemOverride, PlaylistEntry, PlaylistGroup, PlaylistItem, PlaylistItemHeader,
        UUIDType,
    },
    utils::Internable,
};
use std::{collections::HashMap, sync::Arc};
use tuliprox_core::{
    model::{
        generated_guide_id, ConfigTarget, Epg, EpgSourceType, GeneratedChannel, GeneratedEpgConfig, GeneratedGuide,
        GuidePlan, GuideStrategy, GuideWindow,
    },
    utils::{fold_epg_id_arc, with_folded_epg_id},
};
use tuliprox_parser::guide_gen::{capture, window_bounds, CaptureMiss};

/// Maps folded guide id -> `(input_name, source_idx)` for analytics attribution.
pub(crate) type GeneratedEpgOrigins = HashMap<Arc<str>, (Arc<str>, u16)>;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum SourceLimitKey {
    Named(Arc<str>),
    Unnamed(Arc<str>, usize),
}

#[derive(Debug)]
struct SourceCaptureStats {
    label: Arc<str>,
    max_channels: usize,
    accepted_channels: usize,
    skipped_limit: usize,
    matched_channel_name: usize,
    matched_name_pattern: usize,
    matched_gap_fill: usize,
    skipped_real_epg: usize,
    pattern_missed: usize,
    bad_time: usize,
    missed_names: Vec<String>,
}

impl SourceCaptureStats {
    fn new(label: Arc<str>, max_channels: usize) -> Self {
        Self {
            label,
            max_channels,
            accepted_channels: 0,
            skipped_limit: 0,
            matched_channel_name: 0,
            matched_name_pattern: 0,
            matched_gap_fill: 0,
            skipped_real_epg: 0,
            pattern_missed: 0,
            bad_time: 0,
            missed_names: Vec::new(),
        }
    }

    fn record_match(&mut self, strategy: &GuideStrategy) {
        match strategy {
            GuideStrategy::ChannelName(_) => self.matched_channel_name += 1,
            GuideStrategy::NamePattern(_) => self.matched_name_pattern += 1,
            GuideStrategy::GapFill(_) => self.matched_gap_fill += 1,
        }
    }

    fn record_miss_name(&mut self, name: &str) {
        if !name.is_empty() && self.missed_names.len() < 5 && !self.missed_names.iter().any(|seen| seen == name) {
            self.missed_names.push(name.to_string());
        }
    }

    fn evaluated_count(&self) -> usize {
        self.matched_channel_name
            + self.matched_name_pattern
            + self.matched_gap_fill
            + self.skipped_real_epg
            + self.pattern_missed
            + self.bad_time
    }
}

/// Target-wide capture state shared across all inputs of one target run.
#[derive(Debug)]
pub(crate) struct TargetGeneratedEpg {
    pub(crate) guide: GeneratedGuide,
    pub(crate) origins: GeneratedEpgOrigins,
    max_programmes: usize,
    total_programmes: usize,
    skipped_programme_limit: usize,
    sources: HashMap<SourceLimitKey, SourceCaptureStats>,
    source_order: Vec<SourceLimitKey>,
}

impl TargetGeneratedEpg {
    pub(crate) fn new(max_programmes: usize) -> Self {
        Self {
            guide: GeneratedGuide::default(),
            origins: HashMap::new(),
            max_programmes,
            total_programmes: 0,
            skipped_programme_limit: 0,
            sources: HashMap::new(),
            source_order: Vec::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn skipped_by_channel_limit(&self) -> usize {
        self.sources.values().map(|stats| stats.skipped_limit).sum()
    }

    #[cfg(test)]
    pub(crate) fn skipped_by_programme_limit(&self) -> usize { self.skipped_programme_limit }

    #[cfg(test)]
    pub(crate) fn named_source_match_counts(&self, name: &str) -> Option<(usize, usize, usize)> {
        self.sources
            .get(&SourceLimitKey::Named(name.intern()))
            .map(|stats| (stats.matched_channel_name, stats.matched_name_pattern, stats.matched_gap_fill))
    }

    fn stats_mut(&mut self, key: &SourceLimitKey, label: &Arc<str>, max_channels: usize) -> &mut SourceCaptureStats {
        match self.sources.entry(key.clone()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                self.source_order.push(key.clone());
                entry.insert(SourceCaptureStats::new(Arc::clone(label), max_channels))
            }
        }
    }

    /// Emits per-source summaries, limit warnings, and sample missed names once per target run.
    pub(crate) fn log_summary(&self, target_name: &str) {
        for key in &self.source_order {
            let Some(stats) = self.sources.get(key) else {
                continue;
            };
            if stats.skipped_limit > 0 {
                warn!(
                    "Target '{target_name}', generated EPG source '{}': max_channels ({}) reached, skipped {} \
                     channel(s)",
                    stats.label, stats.max_channels, stats.skipped_limit
                );
            }
            if stats.evaluated_count() > 0 {
                info!(
                    "Target '{target_name}', generated EPG '{}': channel_name={}, name_pattern={}, gap_fill={}, \
                     skipped_real_epg={}, pattern_missed={}, bad_time={}",
                    stats.label,
                    stats.matched_channel_name,
                    stats.matched_name_pattern,
                    stats.matched_gap_fill,
                    stats.skipped_real_epg,
                    stats.pattern_missed,
                    stats.bad_time
                );
            }
            if !stats.missed_names.is_empty() {
                debug!(
                    "Target '{target_name}', generated EPG '{}' missed names: {:?}",
                    stats.label, stats.missed_names
                );
            }
        }
        if self.skipped_programme_limit > 0 {
            warn!(
                "Target '{target_name}': MAX_GENERATED_PROGRAMMES ({}) reached, skipped {} channel(s)",
                self.max_programmes, self.skipped_programme_limit
            );
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OverrideEpgIdState {
    Default,
    Fixed,
    Cleared,
}

fn override_epg_id_state(item: &PlaylistItem, locked: &HashMap<UUIDType, Arc<ItemOverride>>) -> OverrideEpgIdState {
    let ov = resolve_item_uuid(item)
        .and_then(|uuid| locked.get(&uuid))
        .or_else(|| item.header.failover_group_uuid.and_then(|uuid| locked.get(&uuid)));
    let Some(ov) = ov else {
        return OverrideEpgIdState::Default;
    };
    match &ov.epg_channel_id {
        FieldDelta::Keep => OverrideEpgIdState::Default,
        FieldDelta::Clear => OverrideEpgIdState::Cleared,
        FieldDelta::Set(id) if id.trim().is_empty() => OverrideEpgIdState::Cleared,
        FieldDelta::Set(_) => OverrideEpgIdState::Fixed,
    }
}

fn channel_field_value(header: &PlaylistItemHeader, field: EpgNameFieldDto) -> &str {
    match field {
        EpgNameFieldDto::Caption => {
            if header.title.is_empty() {
                header.name.as_ref()
            } else {
                header.title.as_ref()
            }
        }
        EpgNameFieldDto::Name => header.name.as_ref(),
        EpgNameFieldDto::Title => header.title.as_ref(),
    }
}

pub(crate) fn estimate_plan_programmes(plan: &GuidePlan, window: &GuideWindow) -> usize {
    let days = usize::from(window.days_past) + 1 + usize::from(window.days_future);
    match plan {
        GuidePlan::Blocks { block_hours, .. } => (days * 24) / usize::from((*block_hours).max(1)),
        GuidePlan::Event { upcoming, ended, block_hours, .. } => {
            let blocks = (days * 24) / usize::from((*block_hours).max(1));
            match (upcoming.is_some(), ended.is_some()) {
                (true, true) => blocks + 2,
                (true, false) | (false, true) => blocks + 1,
                (false, false) => 1,
            }
        }
        GuidePlan::Gaps(config) => (days * 24) / usize::from(config.block_hours.max(1)),
    }
}

/// Earliest `start` among real programmes in `slice_epg` that have not ended yet (`stop > now`),
/// keyed by folded channel id. A channel has a real guide in a window iff `min_start < window_end`.
fn collect_real_epg_min_starts(slice_epg: &[Epg], now: i64) -> HashMap<Arc<str>, i64> {
    let mut min_starts: HashMap<Arc<str>, i64> = HashMap::new();
    for epg in slice_epg {
        for channel in &epg.children {
            let Some(min_start) = channel.programmes.iter().filter(|p| p.stop > now).map(|p| p.start).min() else {
                continue;
            };
            let key = fold_epg_id_arc(&channel.id);
            min_starts.entry(key).and_modify(|current| *current = (*current).min(min_start)).or_insert(min_start);
        }
    }
    min_starts
}

struct InputGeneratedSource<'a> {
    source_idx: usize,
    limit_key: SourceLimitKey,
    label: Arc<str>,
    priority: i16,
    config: &'a Arc<GeneratedEpgConfig>,
    window: Arc<GuideWindow>,
    window_end: i64,
}

fn collect_input_generated_sources(
    input: &tuliprox_core::model::ConfigInput,
    now: i64,
) -> Vec<InputGeneratedSource<'_>> {
    let Some(epg_config) = input.epg.as_ref() else {
        return Vec::new();
    };
    let mut sources = Vec::new();
    for (source_idx, source) in epg_config.sources.iter().enumerate() {
        if source.source_type != EpgSourceType::Generated {
            continue;
        }
        let Some(config) = source.generated.as_ref() else {
            continue;
        };
        let window = GuideWindow {
            timezone: config.timezone,
            days_past: config.days_past,
            days_future: config.days_future,
            now,
        };
        let Ok((_, window_end)) = window_bounds(&window) else {
            warn!(
                "Skipping generated EPG source '{}' for input '{}': window is out of range",
                source.name.as_deref().unwrap_or("generated"),
                input.name
            );
            continue;
        };
        let (limit_key, label) = match source.name.as_ref() {
            Some(name) => (SourceLimitKey::Named(Arc::clone(name)), Arc::clone(name)),
            None => (SourceLimitKey::Unnamed(Arc::clone(&input.name), source_idx), "generated".intern()),
        };
        sources.push(InputGeneratedSource {
            source_idx,
            limit_key,
            label,
            priority: source.priority,
            config,
            window: Arc::new(window),
            window_end,
        });
    }
    sources.sort_by_key(|source| (source.priority, source.source_idx));
    sources
}

enum StrategyAttempt {
    Matched(Option<Arc<str>>),
    HitChannelLimit,
    HitProgrammeLimit,
    NoMatch { blocked_by_real: bool },
}

fn try_source_for_item(
    item: &PlaylistItem,
    input_name: &Arc<str>,
    source: &InputGeneratedSource<'_>,
    has_real: bool,
    override_fixed: bool,
    state: &mut TargetGeneratedEpg,
) -> StrategyAttempt {
    let mut blocked_by_real = false;
    let mut matched = None;
    for strategy in &source.config.strategies {
        match strategy {
            GuideStrategy::GapFill(_) if !has_real => continue,
            GuideStrategy::ChannelName(_) | GuideStrategy::NamePattern(_)
                if has_real && !source.config.override_epg =>
            {
                blocked_by_real = true;
                continue;
            }
            _ => {}
        }
        let text = channel_field_value(&item.header, strategy.field());
        match capture(text, strategy, &source.window) {
            Ok(plan) => {
                matched = Some((strategy, plan));
                break;
            }
            Err(CaptureMiss::Pattern) => {
                let source_stats = state.stats_mut(&source.limit_key, &source.label, source.config.max_channels);
                source_stats.pattern_missed += 1;
                source_stats.record_miss_name(text.trim());
            }
            Err(CaptureMiss::Time) => {
                let source_stats = state.stats_mut(&source.limit_key, &source.label, source.config.max_channels);
                source_stats.bad_time += 1;
                source_stats.record_miss_name(text.trim());
            }
            Err(CaptureMiss::Window) => {}
        }
    }

    let Some((strategy, plan)) = matched else {
        return StrategyAttempt::NoMatch { blocked_by_real };
    };

    let replace_id = !override_fixed && !matches!(plan, GuidePlan::Gaps(_));
    let id = if replace_id {
        let uuid = resolve_item_uuid(item).unwrap_or_else(|| item.get_uuid());
        generated_guide_id(&uuid.0, &item.header.url)
    } else if let Some(existing) = item.header.epg_channel_id.as_ref() {
        Arc::clone(existing)
    } else {
        return StrategyAttempt::NoMatch { blocked_by_real };
    };

    let source_idx_u16 = u16::try_from(source.source_idx).unwrap_or(u16::MAX);
    if state.guide.get(&id).is_none() {
        {
            let source_stats = state.stats_mut(&source.limit_key, &source.label, source.config.max_channels);
            if source_stats.accepted_channels >= source.config.max_channels {
                source_stats.skipped_limit += 1;
                return StrategyAttempt::HitChannelLimit;
            }
        }
        let est = estimate_plan_programmes(&plan, &source.window);
        if state.total_programmes.saturating_add(est) > state.max_programmes {
            state.skipped_programme_limit += 1;
            return StrategyAttempt::HitProgrammeLimit;
        }
        state.total_programmes += est;
        {
            let source_stats = state.stats_mut(&source.limit_key, &source.label, source.config.max_channels);
            source_stats.accepted_channels += 1;
            source_stats.record_match(strategy);
        }

        let caption = item.header.get_name();
        let title = (!caption.is_empty()).then_some(caption);
        let icon = (!item.header.logo.is_empty()).then(|| Arc::clone(&item.header.logo));
        state.guide.insert(GeneratedChannel {
            id: Arc::clone(&id),
            title,
            icon,
            plan,
            window: Arc::clone(&source.window),
        });
        state.origins.insert(fold_epg_id_arc(&id), (Arc::clone(input_name), source_idx_u16));
    } else if with_folded_epg_id(&id, |folded| {
        state
            .origins
            .get(folded)
            .is_some_and(|(origin_input, origin_idx)| origin_input == input_name && *origin_idx == source_idx_u16)
    }) {
        let source_stats = state.stats_mut(&source.limit_key, &source.label, source.config.max_channels);
        source_stats.record_match(strategy);
    }

    StrategyAttempt::Matched(replace_id.then_some(id))
}

/// Captures generated EPG plans for one input slice and updates `epg_channel_id` on matched live items.
pub(crate) fn capture_generated_epg_for_slice(
    target: &ConfigTarget,
    fp: &mut FetchedPlaylist<'_>,
    slice_epg: &[Epg],
    locked_overrides: &HashMap<UUIDType, Arc<ItemOverride>>,
    state: &mut TargetGeneratedEpg,
    now: i64,
) {
    if !target.output.iter().any(|output| output.target_type().supports_epg()) {
        return;
    }
    let sources = collect_input_generated_sources(fp.input, now);
    if sources.is_empty() {
        return;
    }
    if !fp.is_memory() {
        warn!("Disk based playlist modification is not supported for generated EPG!");
        return;
    }

    let real_min_start = collect_real_epg_min_starts(slice_epg, now);
    let input_name = Arc::clone(&fp.input.name);

    for item in fp.items_mut() {
        if !is_live_epg_item(item) {
            continue;
        }
        let override_fixed = match override_epg_id_state(item, locked_overrides) {
            OverrideEpgIdState::Cleared => continue,
            OverrideEpgIdState::Fixed => {
                if item.header.epg_channel_id.as_deref().is_none_or(|id| id.trim().is_empty()) {
                    continue;
                }
                true
            }
            OverrideEpgIdState::Default => false,
        };

        for source in &sources {
            if !source.config.filter.filter(&ValueProvider { pli: item, match_as_ascii: false }) {
                continue;
            }
            let has_real = item.header.epg_channel_id.as_deref().is_some_and(|id| {
                !id.is_empty()
                    && with_folded_epg_id(id, |folded| {
                        real_min_start.get(folded).is_some_and(|&min_start| min_start < source.window_end)
                    })
            });

            match try_source_for_item(item, &input_name, source, has_real, override_fixed, state) {
                StrategyAttempt::Matched(new_id) => {
                    if let Some(new_id) = new_id {
                        item.header.epg_channel_id = Some(new_id);
                    }
                    break;
                }
                StrategyAttempt::HitProgrammeLimit => break,
                StrategyAttempt::HitChannelLimit => {}
                StrategyAttempt::NoMatch { blocked_by_real } => {
                    if blocked_by_real {
                        let source_stats =
                            state.stats_mut(&source.limit_key, &source.label, source.config.max_channels);
                        source_stats.skipped_real_epg += 1;
                    }
                }
            }
        }
    }
}

/// Keeps only generated channels still referenced by live items in `groups`.
pub(crate) fn retain_generated_epg_referenced_by_groups(groups: &[PlaylistGroup], guide: &mut GeneratedGuide) {
    if guide.is_empty() {
        return;
    }
    let referenced = referenced_live_epg_ids_from_groups(groups);
    guide.retain(|channel| with_folded_epg_id(&channel.id, |folded| referenced.contains(folded)));
}

/// Attaches a non-empty `GeneratedGuide` to the merged `Epg`, creating an empty `Epg` when there is no real guide.
pub(crate) fn attach_generated_epg(merged_epg: Option<Epg>, generated: GeneratedGuide) -> Option<Epg> {
    if generated.is_empty() {
        return merged_epg;
    }
    let mut epg = merged_epg.unwrap_or_default();
    epg.generated = Arc::new(generated);
    Some(epg)
}
