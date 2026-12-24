use crate::processor::playlist::overrides::ChannelOrderSet;
use shared::{
    foundation::ValueProvider,
    model::{
        ItemField, OverrideItemKind, PlaylistGroup, PlaylistItemHeader, PlaylistItemType, PluginSortKeys, SortOrder,
        SortTarget,
    },
    utils::natural_cmp,
};
use std::{cmp::Ordering, collections::HashMap, sync::Arc};
use tuliprox_core::{
    model::{is_valid, override_key_for, ConfigSortRule, ConfigTarget, OverrideKey},
    utils::normalized_source_ordinal,
};

fn apply_sort_order(order: SortOrder, ordering: Ordering) -> Ordering {
    match (order, ordering) {
        (SortOrder::None, _) | (_, Ordering::Equal) => Ordering::Equal,
        (SortOrder::Asc, o) => o,
        (SortOrder::Desc, o) => o.reverse(),
    }
}

fn compare_values(natural: bool, left: &str, right: &str) -> Ordering {
    if natural {
        natural_cmp(left, right)
    } else {
        left.cmp(right)
    }
}

fn parse_capture_group_rank(name: &str) -> Option<u32> {
    let suffix = name.strip_prefix('c')?;
    if suffix.is_empty() || !suffix.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    suffix.parse::<u32>().ok()
}

#[derive(Debug)]
struct SequencePattern {
    regex: Arc<regex::Regex>,
    ordered_capture_names: Vec<String>,
}

#[derive(Debug)]
struct SequencePlan {
    patterns: Vec<SequencePattern>,
}

impl SequencePlan {
    fn new(sequence: &[Arc<regex::Regex>]) -> Self {
        let patterns = sequence
            .iter()
            .map(|regex| {
                let mut ordered_capture_names: Vec<(u32, String)> = regex
                    .capture_names()
                    .flatten()
                    .filter_map(|name| parse_capture_group_rank(name).map(|rank| (rank, name.to_owned())))
                    .collect();
                ordered_capture_names.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));

                SequencePattern {
                    regex: Arc::clone(regex),
                    ordered_capture_names: ordered_capture_names.into_iter().map(|(_, name)| name).collect(),
                }
            })
            .collect();

        Self { patterns }
    }
}

#[derive(Debug)]
enum SequenceMatch {
    Matched { sequence_idx: usize, captures: Vec<Option<Arc<str>>> },
    Unmatched,
}

#[derive(Debug)]
struct PreparedRule<'a> {
    rule: &'a ConfigSortRule,
    sequence_plan: Option<SequencePlan>,
}

impl<'a> PreparedRule<'a> {
    fn new(rule: &'a ConfigSortRule) -> Self {
        let sequence_plan = rule.sequence.as_ref().map(|sequence| SequencePlan::new(sequence));
        Self { rule, sequence_plan }
    }
}

#[derive(Debug)]
struct RuleCacheEntry {
    filter_pass: bool,
    value: Option<Arc<str>>,
    sequence_match: Option<SequenceMatch>,
}

fn evaluate_sequence(plan: &SequencePlan, value: &str) -> SequenceMatch {
    for (sequence_idx, pattern) in plan.patterns.iter().enumerate() {
        if let Some(captures) = pattern.regex.captures(value) {
            let ordered_captures = pattern
                .ordered_capture_names
                .iter()
                .map(|name| captures.name(name).map(|capture| Arc::<str>::from(capture.as_str())))
                .collect();
            return SequenceMatch::Matched { sequence_idx, captures: ordered_captures };
        }
    }
    SequenceMatch::Unmatched
}

fn compare_sequence_match(a: &SequenceMatch, b: &SequenceMatch, order: SortOrder, natural: bool) -> Ordering {
    match (a, b) {
        (
            SequenceMatch::Matched { sequence_idx: idx_a, captures: captures_a },
            SequenceMatch::Matched { sequence_idx: idx_b, captures: captures_b },
        ) => {
            // Sequence index is an explicit priority list and is never reversed by DESC.
            let idx_ord = idx_a.cmp(idx_b);
            if idx_ord != Ordering::Equal {
                return idx_ord;
            }

            let capture_count = captures_a.len().max(captures_b.len());
            for index in 0..capture_count {
                let ord = match (captures_a.get(index), captures_b.get(index)) {
                    (Some(Some(v1)), Some(Some(v2))) => compare_values(natural, v1, v2),
                    (Some(Some(_)), Some(None) | None) => Ordering::Greater,
                    (Some(None) | None, Some(Some(_))) => Ordering::Less,
                    _ => Ordering::Equal,
                };
                if ord != Ordering::Equal {
                    return apply_sort_order(order, ord);
                }
            }
            Ordering::Equal
        }
        (SequenceMatch::Matched { .. }, SequenceMatch::Unmatched) => Ordering::Less,
        (SequenceMatch::Unmatched, SequenceMatch::Matched { .. }) => Ordering::Greater,
        (SequenceMatch::Unmatched, SequenceMatch::Unmatched) => Ordering::Equal,
    }
}

fn compare_rule_entries(rule: &PreparedRule, left: &RuleCacheEntry, right: &RuleCacheEntry) -> Ordering {
    match (left.filter_pass, right.filter_pass) {
        (false, false) => return Ordering::Equal,
        (true, false) => return Ordering::Less,
        (false, true) => return Ordering::Greater,
        (true, true) => {}
    }

    match (&left.value, &right.value) {
        (None, None) => Ordering::Equal,
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (Some(value_left), Some(value_right)) => {
            if rule.sequence_plan.is_some() {
                match (&left.sequence_match, &right.sequence_match) {
                    (Some(seq_left), Some(seq_right)) => {
                        compare_sequence_match(seq_left, seq_right, rule.rule.order, rule.rule.natural)
                    }
                    _ => Ordering::Equal,
                }
            } else {
                apply_sort_order(rule.rule.order, compare_values(rule.rule.natural, value_left, value_right))
            }
        }
    }
}

fn build_rule_cache_entry(
    rule: &PreparedRule,
    item: Option<&shared::model::PlaylistItem>,
    match_as_ascii: bool,
) -> RuleCacheEntry {
    let Some(item) = item else {
        return RuleCacheEntry { filter_pass: false, value: None, sequence_match: None };
    };

    let provider = ValueProvider { pli: item, match_as_ascii };
    let filter_pass = rule.rule.filter.filter(&provider);
    if !filter_pass {
        return RuleCacheEntry { filter_pass: false, value: None, sequence_match: None };
    }

    let value = provider.get_typed(rule.rule.field);
    let sequence_match = match (&rule.sequence_plan, value.as_deref()) {
        (Some(sequence_plan), Some(value)) => Some(evaluate_sequence(sequence_plan, value)),
        _ => None,
    };

    RuleCacheEntry { filter_pass: true, value, sequence_match }
}

#[cfg(test)]
fn build_group_rule_cache(rule: &PreparedRule, groups: &[PlaylistGroup], match_as_ascii: bool) -> Vec<RuleCacheEntry> {
    groups.iter().map(|group| build_rule_cache_entry(rule, group.channels.first(), match_as_ascii)).collect()
}

fn build_channel_rule_cache(
    rule: &PreparedRule,
    channels: &[shared::model::PlaylistItem],
    match_as_ascii: bool,
) -> Vec<RuleCacheEntry> {
    channels.iter().map(|channel| build_rule_cache_entry(rule, Some(channel), match_as_ascii)).collect()
}

/// Moves `items` into the order of `indices` (`new[i] = old[indices[i]]`) in
/// place, one cycle of the permutation at a time. `indices` must be a
/// permutation of `0..items.len()`; every caller sorts or validates one.
fn reorder_by_indices<T>(items: &mut [T], indices: &[usize]) {
    debug_assert_eq!(items.len(), indices.len());
    let mut placed = vec![false; indices.len()];
    for start in 0..indices.len() {
        let mut current = start;
        while !placed[current] {
            placed[current] = true;
            let next = indices[current];
            if next == start {
                break;
            }
            items.swap(current, next);
            current = next;
        }
    }
}

#[cfg(test)]
fn playlist_comparator(
    sequence: Option<&Vec<Arc<regex::Regex>>>,
    order: SortOrder,
    value_a: &str,
    value_b: &str,
) -> Ordering {
    if matches!(order, SortOrder::None) && sequence.is_none() {
        return Ordering::Equal;
    }

    if let Some(sequence) = sequence {
        let plan = SequencePlan::new(sequence);
        let left = evaluate_sequence(&plan, value_a);
        let right = evaluate_sequence(&plan, value_b);
        compare_sequence_match(&left, &right, order, false)
    } else {
        apply_sort_order(order, value_a.cmp(value_b))
    }
}

#[cfg(test)]
fn get_group_source_ordinal(group: &PlaylistGroup) -> u32 {
    group.channels.first().map_or(u32::MAX, |c| normalized_source_ordinal(c.header.source_ordinal))
}

fn compare_cached_rule_entries(
    rules: &[PreparedRule<'_>],
    rule_caches: &[Vec<RuleCacheEntry>],
    left_idx: usize,
    right_idx: usize,
) -> Ordering {
    for (rule, cache) in rules.iter().zip(rule_caches.iter()) {
        let ord = compare_rule_entries(rule, &cache[left_idx], &cache[right_idx]);
        if ord != Ordering::Equal {
            return ord;
        }
    }

    // Apply raw-value fallback only after all rule-level comparisons are exhausted.
    for (rule, cache) in rules.iter().zip(rule_caches.iter()) {
        let left = &cache[left_idx];
        let right = &cache[right_idx];
        if let (Some(va), Some(vb)) = (&left.value, &right.value) {
            let fallback = apply_sort_order(rule.rule.order, compare_values(rule.rule.natural, va, vb));
            if fallback != Ordering::Equal {
                return fallback;
            }
        }
    }

    Ordering::Equal
}

fn is_effective_rule(rule: &ConfigSortRule) -> bool {
    rule.order != SortOrder::None || rule.sequence.as_ref().is_some_and(|sequence| !sequence.is_empty())
}

#[derive(Debug)]
pub(in crate::processor) struct SortPlan {
    group_indices: Vec<usize>,
    channel_indices: Vec<Vec<usize>>,
}

fn validate_permutation(indices: &[usize], item_count: usize, label: &str) -> Result<(), String> {
    if indices.len() != item_count {
        return Err(format!("Invalid {label} sort permutation: {} indices for {item_count} items", indices.len()));
    }
    let mut seen = vec![false; item_count];
    for &index in indices {
        if index >= item_count {
            return Err(format!("Invalid {label} sort permutation: index {index} is out of bounds"));
        }
        if std::mem::replace(&mut seen[index], true) {
            return Err(format!("Invalid {label} sort permutation: duplicate index {index}"));
        }
    }
    Ok(())
}

impl SortPlan {
    fn validate(&self, groups: &[PlaylistGroup]) -> Result<(), String> {
        validate_permutation(&self.group_indices, groups.len(), "group")?;
        if self.channel_indices.len() != groups.len() {
            return Err(format!(
                "Invalid channel sort plan: {} permutations for {} groups",
                self.channel_indices.len(),
                groups.len()
            ));
        }
        for (group_index, (group, indices)) in groups.iter().zip(&self.channel_indices).enumerate() {
            validate_permutation(indices, group.channels.len(), &format!("failover group {group_index}"))?;
        }
        Ok(())
    }
}

fn planned_first_channel<'a>(group: &'a PlaylistGroup, indices: &[usize]) -> Option<&'a shared::model::PlaylistItem> {
    indices.first().and_then(|index| group.channels.get(*index))
}

/// `plugin_keys` is the `sort-key` decision, prepared by the async caller: one
/// key per channel, in the view's current order (groups, then channels). The
/// channels of each group are stable-sorted by key after the rules; a key list
/// of the wrong length is ignored. The saved channel order is applied last,
/// after the group order is fixed, so it never moves a whole group.
pub(in crate::processor) fn calculate_sort_plan(
    target: &ConfigTarget,
    groups: &[PlaylistGroup],
    plugin_keys: Option<&PluginSortKeys>,
    channel_order: Option<&ChannelOrderSet>,
) -> SortPlan {
    let (rules, match_as_ascii) =
        target.sort.as_ref().map_or((&[][..], false), |sort| (sort.rules.as_slice(), sort.match_as_ascii));
    let channel_rules: Vec<_> = rules
        .iter()
        .filter(|rule| matches!(rule.target, SortTarget::Channel) && is_effective_rule(rule))
        .map(PreparedRule::new)
        .collect();
    let channel_indices = groups
        .iter()
        .map(|group| {
            let mut indices = (0..group.channels.len()).collect::<Vec<_>>();
            if channel_rules.is_empty() {
                indices.sort_by_key(|index| normalized_source_ordinal(group.channels[*index].header.source_ordinal));
            } else {
                let caches = channel_rules
                    .iter()
                    .map(|rule| build_channel_rule_cache(rule, &group.channels, match_as_ascii))
                    .collect::<Vec<_>>();
                indices.sort_by(|left, right| {
                    compare_cached_rule_entries(&channel_rules, &caches, *left, *right).then_with(|| {
                        normalized_source_ordinal(group.channels[*left].header.source_ordinal)
                            .cmp(&normalized_source_ordinal(group.channels[*right].header.source_ordinal))
                    })
                });
            }
            indices
        })
        .collect::<Vec<_>>();
    let channel_indices = apply_plugin_sort_keys(groups, channel_indices, plugin_keys);

    let group_rules: Vec<_> = rules
        .iter()
        .filter(|rule| matches!(rule.target, SortTarget::Group) && is_effective_rule(rule))
        .map(PreparedRule::new)
        .collect();
    let planned_group_ordinal = |index: usize| {
        planned_first_channel(&groups[index], &channel_indices[index])
            .map_or(u32::MAX, |channel| normalized_source_ordinal(channel.header.source_ordinal))
    };
    let mut group_indices = (0..groups.len()).collect::<Vec<_>>();
    if group_rules.is_empty() {
        group_indices.sort_by_key(|index| planned_group_ordinal(*index));
    } else {
        let caches = group_rules
            .iter()
            .map(|rule| {
                groups
                    .iter()
                    .enumerate()
                    .map(|(index, group)| {
                        build_rule_cache_entry(
                            rule,
                            planned_first_channel(group, &channel_indices[index]),
                            match_as_ascii,
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        group_indices.sort_by(|left, right| {
            compare_cached_rule_entries(&group_rules, &caches, *left, *right)
                .then_with(|| planned_group_ordinal(*left).cmp(&planned_group_ordinal(*right)))
        });
    }

    let channel_indices = apply_channel_order(groups, channel_indices, channel_order, target.filter.persist.as_ref());

    SortPlan { group_indices, channel_indices }
}

/// An episode takes the saved place of its show, so both have the same key in the views that list episodes.
fn follows_show(header: &PlaylistItemHeader) -> bool {
    matches!(header.item_type, PlaylistItemType::Series | PlaylistItemType::LocalSeries)
        && !header.parent_code.is_empty()
}

/// Stable-sorts each group's planned channel order by the saved ranks, as the last step of the
/// plan. Ranked channels come first in saved order; unlisted channels keep their planned order
/// behind them. A key that two channels of the group share gets no rank, like an ambiguous
/// override key. Duplicate counting sees only the channels the persist filter keeps, the same
/// list the Playlist Explorer counts. Identity uses the frozen input id and URL, so target
/// rewrites cannot lose it.
fn apply_channel_order(
    groups: &[PlaylistGroup],
    mut channel_indices: Vec<Vec<usize>>,
    channel_order: Option<&ChannelOrderSet>,
    persist_filter: Option<&shared::foundation::Filter>,
) -> Vec<Vec<usize>> {
    let Some(order) = channel_order else {
        return channel_indices;
    };
    let aliases = order.aliases();
    for (group, indices) in groups.iter().zip(&mut channel_indices) {
        let Some(ranks) = order.ranks_for(group.xtream_cluster, &group.title) else {
            continue;
        };
        let mut keys: Vec<Option<(&str, OverrideKey)>> = Vec::with_capacity(group.channels.len());
        for item in &group.channels {
            let header = &item.header;
            let parent = aliases.parent_of(&header.input_name).unwrap_or(&header.input_name);
            let key = if follows_show(header) {
                Some(OverrideKey::new(OverrideItemKind::Series, header.parent_code.as_ref()))
            } else {
                let frozen_id = header.get_input_stream_id().unwrap_or_else(|| Arc::clone(&header.id));
                let url: &str = if header.input_url.is_empty() { &header.url } else { &header.input_url };
                override_key_for(&frozen_id, url, &header.input_name, header.item_type, aliases)
            };
            keys.push(key.map(|key| (parent, key)));
        }
        let mut counts: HashMap<&(&str, OverrideKey), usize> = HashMap::new();
        for (key, item) in keys.iter().zip(&group.channels) {
            if let Some(key) = key {
                // A filter on the channel number sees the numbers from before the numbering, so it counts every channel.
                let kept = persist_filter
                    .is_none_or(|filter| filter.reads_field(ItemField::Chno) || is_valid(item, filter, false));
                *counts.entry(key).or_insert(0) += usize::from(kept && !follows_show(&item.header));
            }
        }
        let rank_of = |key: &(&str, OverrideKey)| {
            let unique = counts.get(key).is_some_and(|count| *count <= 1);
            unique.then(|| ranks.get(key.0)?.get(&key.1).copied()).flatten()
        };
        let channel_ranks: Vec<u32> =
            keys.iter().map(|key| key.as_ref().and_then(rank_of).unwrap_or(u32::MAX)).collect();
        indices.sort_by_key(|index| channel_ranks.get(*index).copied().unwrap_or(u32::MAX));
    }
    channel_indices
}

/// Stable-sort each group's planned channel order by the plugin's keys.
fn apply_plugin_sort_keys(
    groups: &[PlaylistGroup],
    mut channel_indices: Vec<Vec<usize>>,
    plugin_keys: Option<&PluginSortKeys>,
) -> Vec<Vec<usize>> {
    let Some(keys) = plugin_keys else {
        return channel_indices;
    };
    let total: usize = groups.iter().map(|group| group.channels.len()).sum();
    if keys.len() != total {
        log::warn!("sort-key returned {} keys for {total} channels; ignoring them", keys.len());
        return channel_indices;
    }
    let mut offset = 0;
    for (group, indices) in groups.iter().zip(&mut channel_indices) {
        indices.sort_by(|left, right| keys[offset + *left].cmp(&keys[offset + *right]));
        offset += group.channels.len();
    }
    channel_indices
}

pub(in crate::processor) fn apply_sort_plan(groups: &mut [PlaylistGroup], plan: &SortPlan) -> Result<(), String> {
    plan.validate(groups)?;
    for (group, indices) in groups.iter_mut().zip(&plan.channel_indices) {
        reorder_by_indices(&mut group.channels, indices);
    }
    reorder_by_indices(groups, &plan.group_indices);
    Ok(())
}

pub(in crate::processor) fn sort_playlist(
    target: &ConfigTarget,
    playlist: &mut [PlaylistGroup],
    plugin_keys: Option<&PluginSortKeys>,
    channel_order: Option<&ChannelOrderSet>,
) -> bool {
    let plan = calculate_sort_plan(target, playlist, plugin_keys, channel_order);
    if let Err(error) = apply_sort_plan(playlist, &plan) {
        log::error!("{error}");
        return false;
    }
    true
}

#[cfg(test)]
fn sort_groups(groups: &mut [PlaylistGroup], rules: &[ConfigSortRule], match_as_ascii: bool) {
    let group_rules: Vec<_> = rules
        .iter()
        .filter(|r| matches!(r.target, SortTarget::Group))
        .filter(|r| is_effective_rule(r))
        .map(PreparedRule::new)
        .collect();

    if group_rules.is_empty() {
        groups.sort_by_key(get_group_source_ordinal);
        return;
    }

    let rule_caches: Vec<Vec<RuleCacheEntry>> =
        group_rules.iter().map(|rule| build_group_rule_cache(rule, groups, match_as_ascii)).collect();

    let mut group_indices: Vec<usize> = (0..groups.len()).collect();
    group_indices.sort_by(|left_idx, right_idx| {
        let ord = compare_cached_rule_entries(&group_rules, &rule_caches, *left_idx, *right_idx);
        if ord != Ordering::Equal {
            return ord;
        }

        get_group_source_ordinal(&groups[*left_idx]).cmp(&get_group_source_ordinal(&groups[*right_idx]))
    });

    reorder_by_indices(groups, &group_indices);
}

#[cfg(test)]
fn sort_channels_in_groups(groups: &mut [PlaylistGroup], rules: &[ConfigSortRule], match_as_ascii: bool) {
    let channel_rules: Vec<_> = rules
        .iter()
        .filter(|r| matches!(r.target, SortTarget::Channel))
        .filter(|r| is_effective_rule(r))
        .map(PreparedRule::new)
        .collect();

    if channel_rules.is_empty() {
        for group in groups {
            group.channels.sort_by_key(|a| normalized_source_ordinal(a.header.source_ordinal));
        }
        return;
    }

    for group in groups {
        let rule_caches: Vec<Vec<RuleCacheEntry>> =
            channel_rules.iter().map(|rule| build_channel_rule_cache(rule, &group.channels, match_as_ascii)).collect();

        let mut channel_indices: Vec<usize> = (0..group.channels.len()).collect();
        channel_indices.sort_by(|left_idx, right_idx| {
            let ord = compare_cached_rule_entries(&channel_rules, &rule_caches, *left_idx, *right_idx);
            if ord != Ordering::Equal {
                return ord;
            }

            normalized_source_ordinal(group.channels[*left_idx].header.source_ordinal)
                .cmp(&normalized_source_ordinal(group.channels[*right_idx].header.source_ordinal))
        });

        reorder_by_indices(&mut group.channels, &channel_indices);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        apply_sort_plan, compare_rule_entries, playlist_comparator, reorder_by_indices, sort_channels_in_groups,
        sort_groups, PreparedRule, RuleCacheEntry, SortPlan,
    };
    use shared::{
        foundation::Filter,
        model::{ItemField, PlaylistGroup, PlaylistItem, PlaylistItemHeader, SortOrder, SortTarget, XtreamCluster},
    };
    use std::{cmp::Ordering, sync::Arc};
    use tuliprox_core::model::ConfigSortRule;

    #[test]
    fn reorder_by_indices_matches_a_copy_for_every_permutation_of_five() {
        fn permutations(rest: &[usize], prefix: &mut Vec<usize>, out: &mut Vec<Vec<usize>>) {
            if rest.is_empty() {
                out.push(prefix.clone());
            }
            for (pos, &value) in rest.iter().enumerate() {
                let mut remaining = rest.to_vec();
                remaining.remove(pos);
                prefix.push(value);
                permutations(&remaining, prefix, out);
                prefix.pop();
            }
        }
        let mut all = Vec::new();
        permutations(&[0, 1, 2, 3, 4], &mut Vec::new(), &mut all);
        assert_eq!(all.len(), 120);
        let original = vec!["a", "b", "c", "d", "e"];
        for indices in all {
            let expected: Vec<_> = indices.iter().map(|&index| original[index]).collect();
            let mut items = original.clone();
            reorder_by_indices(&mut items, &indices);
            assert_eq!(items, expected, "{indices:?}");
        }
    }

    fn make_group(id: u32, title: &str, channels: Vec<PlaylistItem>) -> PlaylistGroup {
        PlaylistGroup { id, title: title.into(), channels, xtream_cluster: XtreamCluster::Live }
    }

    #[test]
    fn invalid_sort_plan_does_not_partially_reorder_playlist() {
        let mut groups = vec![
            make_group(
                1,
                "First",
                vec![PlaylistItem { header: PlaylistItemHeader { name: "A".into(), ..Default::default() } }],
            ),
            make_group(
                2,
                "Second",
                vec![PlaylistItem { header: PlaylistItemHeader { name: "B".into(), ..Default::default() } }],
            ),
        ];
        let plan = SortPlan { group_indices: vec![1, 0], channel_indices: vec![vec![0], vec![1]] };

        assert!(apply_sort_plan(&mut groups, &plan).is_err());
        assert_eq!(groups[0].title.as_ref(), "First");
        assert_eq!(groups[1].title.as_ref(), "Second");
    }

    #[test]
    fn test_sort() {
        let channels: Vec<PlaylistItem> = vec![
            ("D", "HD"),
            ("A", "FHD"),
            ("Z", "HD"),
            ("K", "HD"),
            ("B", "HD"),
            ("A", "HD"),
            ("K", "UHD"),
            ("C", "HD"),
            ("L", "FHD"),
            ("R", "UHD"),
            ("T", "SD"),
            ("A", "FHD"),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (name, quality))| PlaylistItem {
            header: PlaylistItemHeader {
                title: format!("Chanel {name} [{quality}]").into(),
                source_ordinal: u32::try_from(i).unwrap(),
                ..Default::default()
            },
        })
        .collect();

        let channel_sort = ConfigSortRule {
            target: SortTarget::Channel,
            field: ItemField::Caption,
            order: SortOrder::Asc,
            natural: false,
            sequence: Some(vec![
                shared::model::REGEX_CACHE.get_or_compile(r"(?P<c1>.*?)\bUHD\b").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"(?P<c1>.*?)\bFHD\b").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"(?P<c1>.*?)\bHD\b").unwrap(),
            ]),
            filter: Filter::default(),
        };

        let mut groups = vec![make_group(1, "G1", channels)];
        sort_channels_in_groups(groups.as_mut_slice(), &[channel_sort], false);

        let expected = vec![
            "Chanel K [UHD]",
            "Chanel R [UHD]",
            "Chanel A [FHD]",
            "Chanel A [FHD]",
            "Chanel L [FHD]",
            "Chanel A [HD]",
            "Chanel B [HD]",
            "Chanel C [HD]",
            "Chanel D [HD]",
            "Chanel K [HD]",
            "Chanel Z [HD]",
            "Chanel T [SD]",
        ]
        .into_iter()
        .map(Into::into)
        .collect::<Vec<Arc<str>>>();

        let sorted = groups
            .into_iter()
            .next()
            .expect("group should exist")
            .channels
            .into_iter()
            .map(|pli| pli.header.title)
            .collect::<Vec<_>>();

        assert_eq!(expected, sorted);
    }

    #[test]
    fn test_sort2() {
        let channels: Vec<PlaylistItem> = vec![
            "US| EAST [FHD] abc",
            "US| EAST [FHD] def",
            "US| EAST [FHD] ghi",
            "US| EAST [HD] jkl",
            "US| EAST [HD] mno",
            "US| EAST [HD] pqrs",
            "US| EAST [HD] tuv",
            "US| EAST [HD] wxy",
            "US| EAST [HD] z",
            "US| EAST [SD] a",
            "US| EAST [FHD] bc",
            "US| EAST [FHD] de",
            "US| EAST [HD] f",
            "US| EAST [HD] h",
            "US| EAST [SD] ijk",
            "US| EAST [SD] l",
            "US| EAST [UHD] m",
            "US| WEST [FHD] no",
            "US| WEST [HD] qrst",
            "US| WEST [HD] uvw",
            "US| (West) xv",
            "US| East d",
            "US| West e",
            "US| West f",
        ]
        .into_iter()
        .enumerate()
        .map(|(i, name)| PlaylistItem {
            header: PlaylistItemHeader {
                title: name.to_string().into(),
                source_ordinal: u32::try_from(i).unwrap(),
                ..Default::default()
            },
        })
        .collect();

        let channel_sort = ConfigSortRule {
            target: SortTarget::Channel,
            field: ItemField::Caption,
            order: SortOrder::Asc,
            natural: false,
            sequence: Some(vec![
                shared::model::REGEX_CACHE.get_or_compile(r"^US\| EAST.*?\[\bUHD\b\](?P<c1>.*)").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"^US\| EAST.*?\[\bFHD\b\](?P<c1>.*)").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"^US\| EAST.*?\[\bHD\b\](?P<c1>.*)").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"^US\| EAST.*?\[\bSD\b\](?P<c1>.*)").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"^US\| WEST.*?\[\bUHD\b\](?P<c1>.*)").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"^US\| WEST.*?\[\bFHD\b\](?P<c1>.*)").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"^US\| WEST.*?\[\bHD\b\](?P<c1>.*)").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"^US\| WEST.*?\[\bSD\b\](?P<c1>.*)").unwrap(),
            ]),
            filter: Filter::default(),
        };

        let mut groups = vec![make_group(1, "G1", channels)];
        sort_channels_in_groups(groups.as_mut_slice(), &[channel_sort], false);

        let expected = vec![
            "US| EAST [UHD] m",
            "US| EAST [FHD] abc",
            "US| EAST [FHD] bc",
            "US| EAST [FHD] de",
            "US| EAST [FHD] def",
            "US| EAST [FHD] ghi",
            "US| EAST [HD] f",
            "US| EAST [HD] h",
            "US| EAST [HD] jkl",
            "US| EAST [HD] mno",
            "US| EAST [HD] pqrs",
            "US| EAST [HD] tuv",
            "US| EAST [HD] wxy",
            "US| EAST [HD] z",
            "US| EAST [SD] a",
            "US| EAST [SD] ijk",
            "US| EAST [SD] l",
            "US| WEST [FHD] no",
            "US| WEST [HD] qrst",
            "US| WEST [HD] uvw",
            "US| (West) xv",
            "US| East d",
            "US| West e",
            "US| West f",
        ]
        .into_iter()
        .map(Into::into)
        .collect::<Vec<Arc<str>>>();

        let sorted = groups
            .into_iter()
            .next()
            .expect("group should exist")
            .channels
            .into_iter()
            .map(|pli| pli.header.title)
            .collect::<Vec<_>>();

        assert_eq!(expected, sorted);
    }

    #[test]
    fn test_sequence_priority_is_not_reversed_for_desc() {
        let mut channels: Vec<PlaylistItem> = vec!["A-1", "B-9", "A-7", "B-2"]
            .into_iter()
            .enumerate()
            .map(|(i, title)| PlaylistItem {
                header: PlaylistItemHeader {
                    title: title.to_string().into(),
                    source_ordinal: u32::try_from(i).unwrap(),
                    ..Default::default()
                },
            })
            .collect();

        let sequence = vec![
            shared::model::REGEX_CACHE.get_or_compile(r"^A-(?P<c1>\d+)$").unwrap(),
            shared::model::REGEX_CACHE.get_or_compile(r"^B-(?P<c1>\d+)$").unwrap(),
        ];

        channels.sort_by(|a, b| {
            let ord = playlist_comparator(Some(&sequence), SortOrder::Desc, &a.header.title, &b.header.title);

            if ord == Ordering::Equal {
                a.header.source_ordinal.cmp(&b.header.source_ordinal)
            } else {
                ord
            }
        });

        let sorted = channels.into_iter().map(|pli| pli.header.title).collect::<Vec<_>>();

        let expected = vec!["A-7", "A-1", "B-9", "B-2"].into_iter().map(Into::into).collect::<Vec<Arc<str>>>();

        assert_eq!(expected, sorted);
    }

    #[test]
    fn test_compare_rule_entries_desc_filter_mismatch() {
        let rule = ConfigSortRule {
            target: SortTarget::Channel,
            field: ItemField::Caption,
            order: SortOrder::Desc,
            natural: false,
            sequence: Some(vec![shared::model::REGEX_CACHE.get_or_compile(r"^A-(?P<c1>\d+)$").unwrap()]),
            filter: Filter::default(),
        };

        let prepared = PreparedRule::new(&rule);
        let pass_with_value = RuleCacheEntry { filter_pass: true, value: Some(Arc::from("A-2")), sequence_match: None };
        let pass_without_value = RuleCacheEntry { filter_pass: true, value: None, sequence_match: None };
        let fail_filter = RuleCacheEntry { filter_pass: false, value: None, sequence_match: None };

        assert_eq!(compare_rule_entries(&prepared, &pass_with_value, &fail_filter), Ordering::Less);
        assert_eq!(compare_rule_entries(&prepared, &fail_filter, &pass_with_value), Ordering::Greater);
        assert_eq!(compare_rule_entries(&prepared, &pass_with_value, &pass_without_value), Ordering::Less);
        assert_eq!(compare_rule_entries(&prepared, &pass_without_value, &pass_with_value), Ordering::Greater);
    }

    #[test]
    fn test_sort_channels_does_not_short_circuit_later_rules_with_raw_value_fallback() {
        let channels: Vec<PlaylistItem> = vec!["A-2-x", "A-1-y"]
            .into_iter()
            .enumerate()
            .map(|(i, title)| PlaylistItem {
                header: PlaylistItemHeader {
                    title: title.to_string().into(),
                    source_ordinal: u32::try_from(i).unwrap(),
                    ..Default::default()
                },
            })
            .collect();

        let first_rule = ConfigSortRule {
            target: SortTarget::Channel,
            field: ItemField::Caption,
            order: SortOrder::Asc,
            natural: false,
            // Both values match the same sequence item and produce equal sequence priority.
            sequence: Some(vec![shared::model::REGEX_CACHE.get_or_compile(r"^A-\d+-.$").unwrap()]),
            filter: Filter::default(),
        };
        let second_rule = ConfigSortRule {
            target: SortTarget::Channel,
            field: ItemField::Caption,
            order: SortOrder::Desc,
            natural: false,
            sequence: None,
            filter: Filter::default(),
        };

        let mut groups = vec![make_group(1, "G1", channels)];
        sort_channels_in_groups(groups.as_mut_slice(), &[first_rule, second_rule], false);
        let sorted = groups[0].channels.iter().map(|pli| pli.header.title.clone()).collect::<Vec<_>>();

        let expected = vec!["A-2-x", "A-1-y"].into_iter().map(Into::into).collect::<Vec<Arc<str>>>();
        assert_eq!(expected, sorted);
    }

    #[test]
    fn test_sort_groups_uses_raw_value_fallback_before_source_ordinal() {
        let group_a = make_group(
            1,
            "A",
            vec![PlaylistItem {
                header: PlaylistItemHeader { title: Arc::from("A-2-x"), source_ordinal: 0, ..Default::default() },
            }],
        );
        let group_b = make_group(
            2,
            "B",
            vec![PlaylistItem {
                header: PlaylistItemHeader { title: Arc::from("A-1-y"), source_ordinal: 1, ..Default::default() },
            }],
        );

        let group_rule = ConfigSortRule {
            target: SortTarget::Group,
            field: ItemField::Caption,
            order: SortOrder::Asc,
            natural: false,
            // Both groups match the same sequence item and produce equal sequence priority.
            sequence: Some(vec![shared::model::REGEX_CACHE.get_or_compile(r"^A-\d+-.$").unwrap()]),
            filter: Filter::default(),
        };

        let mut groups = vec![group_a, group_b];
        sort_groups(&mut groups, &[group_rule], false);

        let sorted = groups.iter().map(|group| group.channels[0].header.title.clone()).collect::<Vec<_>>();
        let expected = vec!["A-1-y", "A-2-x"].into_iter().map(Into::into).collect::<Vec<Arc<str>>>();
        assert_eq!(expected, sorted);
    }

    #[test]
    fn test_sort_groups_normalized_source_ordinal_tiebreaker_pushes_zero_last() {
        let group_zero = make_group(
            1,
            "zero",
            vec![PlaylistItem {
                header: PlaylistItemHeader {
                    title: Arc::from("Same Caption"),
                    source_ordinal: 0,
                    ..Default::default()
                },
            }],
        );
        let group_non_zero = make_group(
            2,
            "non-zero",
            vec![PlaylistItem {
                header: PlaylistItemHeader {
                    title: Arc::from("Same Caption"),
                    source_ordinal: 7,
                    ..Default::default()
                },
            }],
        );

        let group_rule = ConfigSortRule {
            target: SortTarget::Group,
            field: ItemField::Caption,
            order: SortOrder::Asc,
            natural: false,
            // Both groups have the same sequence/rule priority and same caption value.
            sequence: Some(vec![shared::model::REGEX_CACHE.get_or_compile(r"^Same Caption$").unwrap()]),
            filter: Filter::default(),
        };

        let mut groups = vec![group_zero, group_non_zero];
        sort_groups(&mut groups, &[group_rule], false);

        assert_eq!(groups[0].title.as_ref(), "non-zero");
        assert_eq!(groups[0].channels[0].header.source_ordinal, 7);
        assert_eq!(groups[1].title.as_ref(), "zero");
        assert_eq!(groups[1].channels[0].header.source_ordinal, 0);
    }

    #[test]
    fn test_channel_sequence_applies_even_when_order_is_none() {
        let channels: Vec<PlaylistItem> = vec!["HD", "UHD", "FHD", "SD"]
            .into_iter()
            .enumerate()
            .map(|(i, title)| PlaylistItem {
                header: PlaylistItemHeader {
                    title: title.to_string().into(),
                    source_ordinal: u32::try_from(i).unwrap(),
                    ..Default::default()
                },
            })
            .collect();

        let channel_sort = ConfigSortRule {
            target: SortTarget::Channel,
            field: ItemField::Caption,
            order: SortOrder::None,
            natural: false,
            sequence: Some(vec![
                shared::model::REGEX_CACHE.get_or_compile(r"^UHD$").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"^FHD$").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"^HD$").unwrap(),
            ]),
            filter: Filter::default(),
        };

        let mut groups = vec![make_group(1, "G1", channels)];
        sort_channels_in_groups(groups.as_mut_slice(), &[channel_sort], false);

        let sorted = groups[0].channels.iter().map(|pli| pli.header.title.clone()).collect::<Vec<_>>();
        let expected = vec!["UHD", "FHD", "HD", "SD"].into_iter().map(Into::into).collect::<Vec<Arc<str>>>();
        assert_eq!(expected, sorted);
    }

    #[test]
    fn test_group_sequence_applies_even_when_order_is_none() {
        let group_hd = make_group(
            1,
            "hd",
            vec![PlaylistItem {
                header: PlaylistItemHeader { title: Arc::from("HD"), source_ordinal: 2, ..Default::default() },
            }],
        );
        let group_ultra_hd = make_group(
            2,
            "uhd",
            vec![PlaylistItem {
                header: PlaylistItemHeader { title: Arc::from("UHD"), source_ordinal: 3, ..Default::default() },
            }],
        );
        let group_full_hd = make_group(
            3,
            "fhd",
            vec![PlaylistItem {
                header: PlaylistItemHeader { title: Arc::from("FHD"), source_ordinal: 1, ..Default::default() },
            }],
        );

        let group_sort = ConfigSortRule {
            target: SortTarget::Group,
            field: ItemField::Caption,
            order: SortOrder::None,
            natural: false,
            sequence: Some(vec![
                shared::model::REGEX_CACHE.get_or_compile(r"^UHD$").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"^FHD$").unwrap(),
                shared::model::REGEX_CACHE.get_or_compile(r"^HD$").unwrap(),
            ]),
            filter: Filter::default(),
        };

        let mut groups = vec![group_hd, group_ultra_hd, group_full_hd];
        sort_groups(&mut groups, &[group_sort], false);

        let sorted = groups.iter().map(|group| group.channels[0].header.title.clone()).collect::<Vec<_>>();
        let expected = vec!["UHD", "FHD", "HD"].into_iter().map(Into::into).collect::<Vec<Arc<str>>>();
        assert_eq!(expected, sorted);
    }

    #[test]
    fn test_empty_sequence_with_none_order_is_ignored() {
        let channels: Vec<PlaylistItem> = vec!["B", "A"]
            .into_iter()
            .enumerate()
            .map(|(i, title)| PlaylistItem {
                header: PlaylistItemHeader {
                    title: title.to_string().into(),
                    source_ordinal: u32::try_from(i + 1).unwrap(),
                    ..Default::default()
                },
            })
            .collect();

        let channel_sort = ConfigSortRule {
            target: SortTarget::Channel,
            field: ItemField::Caption,
            order: SortOrder::None,
            natural: false,
            sequence: Some(vec![]),
            filter: Filter::default(),
        };

        let mut groups = vec![make_group(1, "G1", channels)];
        sort_channels_in_groups(groups.as_mut_slice(), &[channel_sort], false);

        let sorted = groups[0].channels.iter().map(|pli| pli.header.title.clone()).collect::<Vec<_>>();
        let expected = vec!["B", "A"].into_iter().map(Into::into).collect::<Vec<Arc<str>>>();
        assert_eq!(expected, sorted);
    }

    #[test]
    fn test_natural_sort_orders_embedded_numbers_numerically() {
        let channels: Vec<PlaylistItem> = vec!["Chan 10", "Chan 2", "Chan 1", "Chan 002"]
            .into_iter()
            .enumerate()
            .map(|(i, title)| PlaylistItem {
                header: PlaylistItemHeader {
                    title: title.to_string().into(),
                    source_ordinal: u32::try_from(i + 1).unwrap(),
                    ..Default::default()
                },
            })
            .collect();

        let channel_sort = ConfigSortRule {
            target: SortTarget::Channel,
            field: ItemField::Caption,
            order: SortOrder::Asc,
            natural: true,
            sequence: None,
            filter: Filter::default(),
        };

        let mut groups = vec![make_group(1, "G1", channels)];
        sort_channels_in_groups(groups.as_mut_slice(), &[channel_sort], false);

        let sorted = groups[0].channels.iter().map(|pli| pli.header.title.clone()).collect::<Vec<_>>();
        let expected =
            vec!["Chan 1", "Chan 2", "Chan 002", "Chan 10"].into_iter().map(Into::into).collect::<Vec<Arc<str>>>();
        assert_eq!(expected, sorted);
    }
}
