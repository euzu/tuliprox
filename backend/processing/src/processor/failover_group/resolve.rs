//! Pure failover group resolution over catalog entries.
//!
//! Processing feeds it the playlist, the REST preview feeds it the persisted catalog; both get the same
//! groups because this is the only place that decides which channel ends up in which group.

use indexmap::IndexMap;
use shared::{
    model::{
        compile_selector_regex, AutoGroupOverrideDto, ChannelMemberRefDto, EpgConflictMode, FailoverGroupPolicy,
        FailoverGroupingMode, FailoverGroupsConfig, FailoverOverrideDiagnosticsDto, InactiveManualGroupDto,
        ManualFailoverGroupDto, MemberSelectorDto, SelectorReportDto, SelectorStatus, TargetFailoverOverridesDto,
        UUIDType, UnresolvedRefDto, MIN_GROUP_MEMBERS,
    },
    utils::hash_string,
};
use std::collections::{HashMap, HashSet};

/// One eligible live channel as the resolution sees it.
#[derive(Debug, Clone, Copy)]
pub struct CatalogEntry<'a> {
    pub member_ref: &'a ChannelMemberRefDto,
    /// `None`: the channel opted out of automatic grouping (DSL `@failover_group = ""`) or has no usable key.
    pub natural_key: Option<&'a str>,
    pub dsl_forced: bool,
    pub epg_channel_id: Option<&'a str>,
    pub name: &'a str,
    pub title: &'a str,
    pub playlist_group: &'a str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateOrigin {
    Manual,
    Auto,
    AutoEdited,
}

#[derive(Debug, Clone)]
pub struct ResolvedCandidate {
    /// Manual group id or auto key (including the EPG suffix of split buckets).
    pub key: String,
    pub origin: CandidateOrigin,
    pub policy: FailoverGroupPolicy,
    /// Indices into the catalog in member order.
    pub entries: Vec<usize>,
    pub unresolved: Vec<ChannelMemberRefDto>,
    pub epg_split: bool,
    pub name: Option<String>,
    pub logo: Option<String>,
    pub epg_channel_id: Option<String>,
    pub playlist_group: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct FailoverGroupResolution {
    pub candidates: Vec<ResolvedCandidate>,
    pub diagnostics: FailoverOverrideDiagnosticsDto,
}

/// Manual ids and auto keys live in separate namespaces so `zdf` can exist in both.
pub fn group_uuid(target: &str, origin: CandidateOrigin, key: &str) -> UUIDType {
    let namespace = match origin {
        CandidateOrigin::Manual => "manual",
        CandidateOrigin::Auto | CandidateOrigin::AutoEdited => "auto",
    };
    hash_string(&format!("failover-group|{target}|{namespace}|{key}"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Claim {
    #[default]
    Free,
    Exclusive,
    Shared(usize),
}

impl Claim {
    const fn is_taken(self) -> bool { !matches!(self, Self::Free) }

    fn take(&mut self, shared: bool) -> bool {
        match *self {
            Self::Free => {
                *self = if shared { Self::Shared(1) } else { Self::Exclusive };
                true
            }
            Self::Shared(count) if shared => {
                *self = Self::Shared(count + 1);
                true
            }
            Self::Exclusive | Self::Shared(_) => false,
        }
    }

    fn release(&mut self, shared: bool) {
        if shared {
            if let Self::Shared(count) = *self {
                *self = if count <= 1 { Self::Free } else { Self::Shared(count - 1) };
            }
        } else if matches!(*self, Self::Exclusive) {
            *self = Self::Free;
        }
    }
}

type MemberIndex<'a> = HashMap<&'a ChannelMemberRefDto, usize>;
type RegexCache<'a> = HashMap<&'a str, Option<regex::Regex>>;

struct CatalogView<'a, 'b> {
    catalog: &'a [CatalogEntry<'b>],
    index: &'a MemberIndex<'b>,
    excluded: &'a HashSet<&'b ChannelMemberRefDto>,
}

struct DynamicFilter<'a> {
    input: Option<&'a str>,
    name: Option<&'a str>,
    title: Option<&'a str>,
    group: Option<&'a str>,
    epg_channel_id: Option<&'a str>,
}

enum SelectorParse<'a> {
    Invalid,
    Valid(DynamicFilter<'a>, Option<regex::Regex>),
}

fn non_empty_trimmed(value: &str) -> Option<&str> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn compile_cached<'a>(cache: &mut RegexCache<'a>, pattern: &'a str) -> Option<regex::Regex> {
    cache.entry(pattern).or_insert_with(|| compile_selector_regex(pattern).ok()).clone()
}

fn parse_dynamic_selector<'a>(selector: &'a MemberSelectorDto, regex_cache: &mut RegexCache<'a>) -> SelectorParse<'a> {
    if selector.stream_id.is_some() {
        return SelectorParse::Invalid;
    }
    let filter = DynamicFilter {
        input: non_empty_trimmed(&selector.input),
        name: selector.name.as_deref().and_then(non_empty_trimmed),
        title: selector.title.as_deref().and_then(non_empty_trimmed),
        group: selector.group.as_deref().and_then(non_empty_trimmed),
        epg_channel_id: selector.epg_channel_id.as_deref().and_then(non_empty_trimmed),
    };
    let pattern = selector.name_regex.as_deref().filter(|p| !p.trim().is_empty());
    if filter.input.is_none()
        && filter.name.is_none()
        && filter.title.is_none()
        && filter.group.is_none()
        && filter.epg_channel_id.is_none()
        && pattern.is_none()
    {
        return SelectorParse::Invalid;
    }
    let compiled_regex = match pattern {
        Some(pat) => {
            let Some(regex) = compile_cached(regex_cache, pat) else {
                return SelectorParse::Invalid;
            };
            Some(regex)
        }
        None => None,
    };
    SelectorParse::Valid(filter, compiled_regex)
}

fn eq_case_insensitive(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        a.eq_ignore_ascii_case(b)
    } else {
        a.to_lowercase() == b.to_lowercase()
    }
}

fn matches_dynamic_selector(
    entry: &CatalogEntry<'_>,
    filter: &DynamicFilter<'_>,
    regex: Option<&regex::Regex>,
) -> bool {
    if let Some(input) = filter.input {
        if entry.member_ref.input.trim() != input {
            return false;
        }
    }
    if let Some(name) = filter.name {
        if entry.name.trim() != name {
            return false;
        }
    }
    if let Some(title) = filter.title {
        if entry.title.trim() != title {
            return false;
        }
    }
    if let Some(group) = filter.group {
        if entry.playlist_group.trim() != group {
            return false;
        }
    }
    if let Some(epg) = filter.epg_channel_id {
        let Some(entry_epg) = entry.epg_channel_id.and_then(non_empty_trimmed) else {
            return false;
        };
        if !eq_case_insensitive(entry_epg, epg) {
            return false;
        }
    }
    if let Some(regex) = regex {
        if !regex.is_match(entry.name) {
            return false;
        }
    }
    true
}

fn sort_catalog_indices(catalog: &[CatalogEntry<'_>], indices: &mut [usize]) {
    indices.sort_by(|&a, &b| {
        let ea = &catalog[a];
        let eb = &catalog[b];
        ea.name
            .cmp(eb.name)
            .then_with(|| ea.member_ref.input.cmp(&eb.member_ref.input))
            .then_with(|| ea.member_ref.stream_id.cmp(&eb.member_ref.stream_id))
    });
}

fn push_selector_report(
    reports: &mut Vec<SelectorReportDto>,
    group: &str,
    manual: bool,
    index: usize,
    selector: &MemberSelectorDto,
    status: SelectorStatus,
    matched: Vec<ChannelMemberRefDto>,
) {
    reports.push(SelectorReportDto {
        group: group.to_string(),
        manual,
        index,
        selector: selector.clone(),
        status,
        matched,
    });
}

struct Bucket {
    entries: Vec<usize>,
    has_dsl_forced: bool,
    epg_split: bool,
}

fn natural_buckets(
    config: &FailoverGroupsConfig,
    catalog: &[CatalogEntry<'_>],
    include: impl Fn(usize) -> bool,
) -> IndexMap<String, Bucket> {
    let mut buckets: IndexMap<String, Bucket> = IndexMap::new();
    for (idx, entry) in catalog.iter().enumerate() {
        if config.mode == FailoverGroupingMode::Manual && !entry.dsl_forced {
            continue;
        }
        let Some(key) = entry.natural_key.filter(|key| !key.trim().is_empty()) else {
            continue;
        };
        if !include(idx) {
            continue;
        }
        let slot = match buckets.get_index_of(key) {
            Some(slot) => slot,
            None => {
                buckets
                    .insert_full(
                        key.to_string(),
                        Bucket { entries: Vec::new(), has_dsl_forced: false, epg_split: false },
                    )
                    .0
            }
        };
        let bucket = &mut buckets[slot];
        bucket.entries.push(idx);
        bucket.has_dsl_forced |= entry.dsl_forced;
    }

    if config.epg_conflict == EpgConflictMode::Split {
        split_epg_buckets(catalog, buckets)
    } else {
        buckets
    }
}

fn split_epg_buckets(catalog: &[CatalogEntry<'_>], buckets: IndexMap<String, Bucket>) -> IndexMap<String, Bucket> {
    let mut split: IndexMap<String, Bucket> = IndexMap::with_capacity(buckets.len());
    for (key, bucket) in buckets {
        if bucket.has_dsl_forced {
            split.insert(key, bucket);
            continue;
        }

        let mut by_epg: IndexMap<String, Vec<usize>> = IndexMap::new();
        for &idx in &bucket.entries {
            if let Some(epg) = catalog[idx].epg_channel_id {
                let normalized = epg.trim().to_lowercase();
                if !normalized.is_empty() {
                    by_epg.entry(normalized).or_default().push(idx);
                }
            }
        }

        if by_epg.len() >= 2 {
            for (epg_id, entries) in by_epg {
                split.insert(format!("{key}|{epg_id}"), Bucket { entries, has_dsl_forced: false, epg_split: true });
            }
        } else {
            split.insert(key, bucket);
        }
    }
    split
}

struct ManualGroupState<'a> {
    group: &'a ManualFailoverGroupDto,
    matched: Vec<usize>,
    in_group: HashSet<usize>,
    unresolved: Vec<ChannelMemberRefDto>,
}

fn expand_manual_dynamic<'a>(
    state: &mut ManualGroupState<'_>,
    sel_idx: usize,
    selector: &'a MemberSelectorDto,
    cat: &CatalogView<'_, '_>,
    claims: &mut [Claim],
    regex_cache: &mut RegexCache<'a>,
    diagnostics: &mut FailoverOverrideDiagnosticsDto,
) {
    let SelectorParse::Valid(filter, regex) = parse_dynamic_selector(selector, regex_cache) else {
        push_selector_report(
            &mut diagnostics.selector_reports,
            &state.group.id,
            true,
            sel_idx,
            selector,
            SelectorStatus::Unresolved,
            Vec::new(),
        );
        return;
    };

    let mut hits: Vec<usize> = cat
        .catalog
        .iter()
        .enumerate()
        .filter(|(_, entry)| {
            !cat.excluded.contains(entry.member_ref) && matches_dynamic_selector(entry, &filter, regex.as_ref())
        })
        .map(|(idx, _)| idx)
        .collect();

    if regex.is_some() {
        if hits.is_empty() {
            push_selector_report(
                &mut diagnostics.selector_reports,
                &state.group.id,
                true,
                sel_idx,
                selector,
                SelectorStatus::Unresolved,
                Vec::new(),
            );
            return;
        }
        sort_catalog_indices(cat.catalog, &mut hits);
        let matched_refs = hits.iter().map(|&idx| cat.catalog[idx].member_ref.clone()).collect();
        push_selector_report(
            &mut diagnostics.selector_reports,
            &state.group.id,
            true,
            sel_idx,
            selector,
            SelectorStatus::Resolved,
            matched_refs,
        );
        for idx in hits {
            if !state.in_group.contains(&idx) && claims[idx].take(state.group.shared) {
                state.in_group.insert(idx);
                state.matched.push(idx);
            }
        }
        return;
    }

    match hits.as_slice() {
        [] => {
            push_selector_report(
                &mut diagnostics.selector_reports,
                &state.group.id,
                true,
                sel_idx,
                selector,
                SelectorStatus::Unresolved,
                Vec::new(),
            );
        }
        &[idx] => {
            let member_ref = cat.catalog[idx].member_ref.clone();
            push_selector_report(
                &mut diagnostics.selector_reports,
                &state.group.id,
                true,
                sel_idx,
                selector,
                SelectorStatus::Resolved,
                vec![member_ref.clone()],
            );
            if !state.in_group.contains(&idx) {
                if claims[idx].take(state.group.shared) {
                    state.in_group.insert(idx);
                    state.matched.push(idx);
                } else if !diagnostics.conflicting_refs.contains(&member_ref) {
                    diagnostics.conflicting_refs.push(member_ref);
                }
            }
        }
        _ => {
            let matched_refs = hits.iter().map(|&idx| cat.catalog[idx].member_ref.clone()).collect();
            push_selector_report(
                &mut diagnostics.selector_reports,
                &state.group.id,
                true,
                sel_idx,
                selector,
                SelectorStatus::Ambiguous,
                matched_refs,
            );
        }
    }
}

/// Rule 1: manual groups claim their refs, first claim wins. A group with too few resolvable refs is
/// inactive and releases its claims again. Duplicate manual ids are ignored after the first group, so
/// two entries with the same id cannot materialize the same group uuid twice.
fn resolve_manual_groups<'a>(
    config: &FailoverGroupsConfig,
    overrides: &'a TargetFailoverOverridesDto,
    cat: &CatalogView<'_, '_>,
    claims: &mut [Claim],
    regex_cache: &mut RegexCache<'a>,
    out: &mut FailoverGroupResolution,
) {
    let mut seen_ids: HashSet<&str> = HashSet::with_capacity(overrides.groups.len());
    for group in &overrides.groups {
        if !seen_ids.insert(group.id.as_str()) {
            continue;
        }
        let mut state = ManualGroupState {
            group,
            matched: Vec::with_capacity(group.members.len()),
            in_group: HashSet::with_capacity(group.members.len()),
            unresolved: Vec::new(),
        };
        for (sel_idx, selector) in group.members.iter().enumerate() {
            if let Some(member) = selector.as_static_ref() {
                match cat.index.get(&member) {
                    Some(&idx) if state.in_group.contains(&idx) => {}
                    Some(&idx) if claims[idx].take(group.shared) => {
                        state.in_group.insert(idx);
                        state.matched.push(idx);
                    }
                    _ => state.unresolved.push(member),
                }
                continue;
            }
            expand_manual_dynamic(&mut state, sel_idx, selector, cat, claims, regex_cache, &mut out.diagnostics);
        }

        out.diagnostics.unresolved_refs.extend(
            state
                .unresolved
                .iter()
                .map(|member| UnresolvedRefDto { group: group.id.clone(), member_ref: member.clone() }),
        );

        if state.matched.len() < MIN_GROUP_MEMBERS {
            for &idx in &state.matched {
                claims[idx].release(group.shared);
            }
            out.diagnostics
                .inactive_manual_groups
                .push(InactiveManualGroupDto { id: group.id.clone(), resolved: state.matched.len() });
            continue;
        }

        out.candidates.push(ResolvedCandidate {
            key: group.id.clone(),
            origin: CandidateOrigin::Manual,
            policy: group.policy.unwrap_or(config.policy),
            entries: state.matched,
            unresolved: state.unresolved,
            epg_split: false,
            name: Some(group.name.clone()),
            logo: group.logo.clone(),
            epg_channel_id: group.epg_channel_id.clone(),
            playlist_group: group.playlist_group.clone(),
        });
    }
}

/// Exclusive `add` claims of the auto overrides (rule 2). Claims are the entries an override pulled out of
/// their natural bucket, in `add` order, indexed by override.
struct AddClaims {
    claimed: Vec<bool>,
    per_override: Vec<Vec<usize>>,
}

impl AddClaims {
    fn release(&mut self, override_idx: usize) {
        for idx in self.per_override[override_idx].drain(..) {
            self.claimed[idx] = false;
        }
    }
}

struct AutoContext<'o, 'c, 'b> {
    config: &'c FailoverGroupsConfig,
    cat: &'c CatalogView<'c, 'b>,
    overrides: &'o [AutoGroupOverrideDto],
    /// First override per auto key; later duplicates are ignored (validation flags them).
    by_key: HashMap<&'o str, usize>,
}

impl<'o> AutoContext<'o, '_, '_> {
    fn is_effective(&self, override_idx: usize) -> bool {
        self.by_key.get(self.overrides[override_idx].auto_key.as_str()) == Some(&override_idx)
    }

    /// Claims every `add` ref of an override whose bucket exists, before buckets are built, so the result does
    /// not depend on bucket iteration order. Overrides without a natural bucket are stale and claim nothing.
    fn claim_adds(&self, claims: &[Claim], diagnostics: &mut FailoverOverrideDiagnosticsDto) -> AddClaims {
        let mut add_claims = AddClaims {
            claimed: vec![false; self.cat.catalog.len()],
            per_override: vec![Vec::new(); self.overrides.len()],
        };
        if self.overrides.iter().all(|ao| ao.disabled || ao.add.is_empty()) {
            return add_claims;
        }

        let existing = natural_buckets(self.config, self.cat.catalog, |idx| {
            !claims[idx].is_taken() && !self.cat.excluded.contains(self.cat.catalog[idx].member_ref)
        });
        for (override_idx, ao) in self.overrides.iter().enumerate() {
            if ao.disabled || !self.is_effective(override_idx) || !existing.contains_key(ao.auto_key.as_str()) {
                continue;
            }
            for add_ref in &ao.add {
                let Some(&idx) = self.cat.index.get(add_ref) else {
                    continue;
                };
                if claims[idx].is_taken() || add_claims.claimed[idx] {
                    if !diagnostics.conflicting_refs.contains(add_ref)
                        && !add_claims.per_override[override_idx].contains(&idx)
                    {
                        diagnostics.conflicting_refs.push(add_ref.clone());
                    }
                    continue;
                }
                add_claims.claimed[idx] = true;
                add_claims.per_override[override_idx].push(idx);
            }
        }
        add_claims
    }

    /// Natural buckets without claimed entries. A claim is released, and its channels return to their natural
    /// buckets, when its override can not materialize a group: the target bucket vanished (all its natural
    /// members were claimed away) or the resulting group has fewer than `MIN_GROUP_MEMBERS` members. Releasing
    /// can grow other buckets, so one override is released at a time (first in override order) until stable.
    fn final_buckets(
        &self,
        claims: &[Claim],
        add_claims: &mut AddClaims,
        regex_cache: &mut RegexCache<'o>,
    ) -> IndexMap<String, Bucket> {
        loop {
            let buckets = natural_buckets(self.config, self.cat.catalog, |idx| {
                !claims[idx].is_taken()
                    && !add_claims.claimed[idx]
                    && !self.cat.excluded.contains(self.cat.catalog[idx].member_ref)
            });
            let unproductive = self.overrides.iter().enumerate().find(|&(override_idx, ao)| {
                let claimed = &add_claims.per_override[override_idx];
                !claimed.is_empty()
                    && buckets.get(ao.auto_key.as_str()).is_none_or(|bucket| {
                        self.apply_override(bucket.entries.clone(), ao, claimed, regex_cache, None).len()
                            < MIN_GROUP_MEMBERS
                    })
            });
            let Some((override_idx, _)) = unproductive else {
                return buckets;
            };
            add_claims.release(override_idx);
        }
    }

    fn unresolved_refs(&self, ao: &AutoGroupOverrideDto) -> Vec<ChannelMemberRefDto> {
        let mut unresolved: Vec<ChannelMemberRefDto> = Vec::new();
        for member in
            ao.order.iter().filter_map(MemberSelectorDto::as_static_ref).chain(ao.add.iter().chain(&ao.remove).cloned())
        {
            if !self.cat.index.contains_key(&member) && !unresolved.contains(&member) {
                unresolved.push(member);
            }
        }
        unresolved
    }

    /// Rule 5: `remove`, claimed `add`s, then `order`; members missing from `order` follow in catalog order.
    fn apply_override(
        &self,
        mut members: Vec<usize>,
        ao: &'o AutoGroupOverrideDto,
        claimed: &[usize],
        regex_cache: &mut RegexCache<'o>,
        mut reports: Option<&mut Vec<SelectorReportDto>>,
    ) -> Vec<usize> {
        if !ao.remove.is_empty() {
            let removed: HashSet<&ChannelMemberRefDto> = ao.remove.iter().collect();
            members.retain(|&idx| !removed.contains(self.cat.catalog[idx].member_ref));
        }
        members.extend_from_slice(claimed);

        if ao.order.is_empty() {
            return members;
        }
        let present: HashSet<usize> = members.iter().copied().collect();
        let mut ordered = Vec::with_capacity(members.len());
        let mut used = HashSet::with_capacity(members.len());
        for (ord_idx, ord_sel) in ao.order.iter().enumerate() {
            if let Some(ord_ref) = ord_sel.as_static_ref() {
                if let Some(&idx) = self.cat.index.get(&ord_ref) {
                    if present.contains(&idx) && used.insert(idx) {
                        ordered.push(idx);
                    }
                }
                continue;
            }

            let SelectorParse::Valid(filter, regex) = parse_dynamic_selector(ord_sel, regex_cache) else {
                if let Some(reports) = reports.as_deref_mut() {
                    push_selector_report(
                        reports,
                        &ao.auto_key,
                        false,
                        ord_idx,
                        ord_sel,
                        SelectorStatus::Unresolved,
                        Vec::new(),
                    );
                }
                continue;
            };

            let mut hits: Vec<usize> = members
                .iter()
                .copied()
                .filter(|&idx| matches_dynamic_selector(&self.cat.catalog[idx], &filter, regex.as_ref()))
                .collect();
            sort_catalog_indices(self.cat.catalog, &mut hits);
            if let Some(reports) = reports.as_deref_mut() {
                let status = if hits.is_empty() { SelectorStatus::Unresolved } else { SelectorStatus::Resolved };
                let matched = hits.iter().map(|&idx| self.cat.catalog[idx].member_ref.clone()).collect();
                push_selector_report(reports, &ao.auto_key, false, ord_idx, ord_sel, status, matched);
            }
            for idx in hits {
                if used.insert(idx) {
                    ordered.push(idx);
                }
            }
        }
        ordered.extend(members.iter().copied().filter(|idx| !used.contains(idx)));
        ordered
    }
}

fn resolve_auto_groups<'o>(
    config: &FailoverGroupsConfig,
    overrides: Option<&'o TargetFailoverOverridesDto>,
    cat: &CatalogView<'_, '_>,
    claims: &[Claim],
    regex_cache: &mut RegexCache<'o>,
    out: &mut FailoverGroupResolution,
) {
    let auto_overrides: &[AutoGroupOverrideDto] = overrides.map_or(&[], |o| &o.auto_overrides);
    let mut by_key = HashMap::with_capacity(auto_overrides.len());
    for (idx, ao) in auto_overrides.iter().enumerate() {
        by_key.entry(ao.auto_key.as_str()).or_insert(idx);
    }
    let ctx = AutoContext { config, cat, overrides: auto_overrides, by_key };

    let mut add_claims = ctx.claim_adds(claims, &mut out.diagnostics);
    let buckets = ctx.final_buckets(claims, &mut add_claims, regex_cache);

    out.diagnostics.stale_auto_overrides.extend(
        auto_overrides
            .iter()
            .enumerate()
            .filter(|(idx, ao)| ctx.is_effective(*idx) && !buckets.contains_key(ao.auto_key.as_str()))
            .map(|(_, ao)| ao.auto_key.clone()),
    );

    for (key, bucket) in buckets {
        let override_idx = ctx.by_key.get(key.as_str()).copied();
        let ao = override_idx.map(|idx| &auto_overrides[idx]);
        if ao.is_some_and(|ao| ao.disabled) {
            out.diagnostics.dissolved.push(key);
            continue;
        }

        let (entries, unresolved) = match (override_idx, ao) {
            (Some(override_idx), Some(ao)) => {
                let unresolved = ctx.unresolved_refs(ao);
                out.diagnostics.unresolved_refs.extend(
                    unresolved.iter().map(|member| UnresolvedRefDto { group: key.clone(), member_ref: member.clone() }),
                );
                let entries = ctx.apply_override(
                    bucket.entries,
                    ao,
                    &add_claims.per_override[override_idx],
                    regex_cache,
                    Some(&mut out.diagnostics.selector_reports),
                );
                (entries, unresolved)
            }
            _ => (bucket.entries, Vec::new()),
        };
        if entries.len() < MIN_GROUP_MEMBERS {
            continue;
        }

        out.candidates.push(ResolvedCandidate {
            key,
            origin: if ao.is_some() { CandidateOrigin::AutoEdited } else { CandidateOrigin::Auto },
            policy: ao.and_then(|ao| ao.policy).unwrap_or(config.policy),
            entries,
            unresolved,
            epg_split: bucket.epg_split,
            name: ao.and_then(|ao| ao.name.clone()),
            logo: ao.and_then(|ao| ao.logo.clone()),
            epg_channel_id: ao.and_then(|ao| ao.epg_channel_id.clone()),
            playlist_group: ao.and_then(|ao| ao.playlist_group.clone()),
        });
    }
}

/// Resolves manual and automatic failover groups. Precedence for a channel: manual group, auto override `add`,
/// `excluded`, natural auto bucket; non-shared manual groups hold channels exclusively while `shared` manual
/// groups may share channels with one another.
pub fn resolve_failover_groups(
    config: &FailoverGroupsConfig,
    overrides: Option<&TargetFailoverOverridesDto>,
    catalog: &[CatalogEntry<'_>],
) -> FailoverGroupResolution {
    let mut out = FailoverGroupResolution::default();
    let mut index: MemberIndex<'_> = HashMap::with_capacity(catalog.len());
    for (idx, entry) in catalog.iter().enumerate() {
        index.entry(entry.member_ref).or_insert(idx);
    }
    let excluded: HashSet<&ChannelMemberRefDto> = overrides.map_or_else(HashSet::new, |o| o.excluded.iter().collect());
    let cat = CatalogView { catalog, index: &index, excluded: &excluded };
    let mut claims = vec![Claim::Free; catalog.len()];
    let mut regex_cache = RegexCache::new();

    if let Some(overrides) = overrides {
        resolve_manual_groups(config, overrides, &cat, &mut claims, &mut regex_cache, &mut out);
    }
    resolve_auto_groups(config, overrides, &cat, &claims, &mut regex_cache, &mut out);
    out
}
