use super::resolve::{
    group_uuid, resolve_failover_groups, CandidateOrigin, CatalogEntry, FailoverGroupResolution, ResolvedCandidate,
};
use crate::processor::{
    match_key::{extract_normalized_match_key, MatchKeyNormalizer},
    playlist::overrides::resolve_item_uuid,
};
use log::{debug, info};
use shared::{
    model::{
        archive_info, CatchupProperties, ChannelMemberRefDto, FailoverGroupsConfig, FailoverOverrideDiagnosticsDto,
        LiveStreamProperties, PlaylistGroup, PlaylistItem, PlaylistItemHeader, SelectorStatus, StreamProperties,
        TargetFailoverOverridesDto, UUIDType, XtreamCluster, MANAGED_CHANNEL_ID_PREFIX,
    },
    utils::{create_alias_uuid, deunicode_string, token_quality, Internable},
};
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tuliprox_repository::{CatalogRecord, FailoverGroupBatch, FailoverGroupOrigin, PendingFailoverGroup};

impl From<CandidateOrigin> for FailoverGroupOrigin {
    fn from(origin: CandidateOrigin) -> Self {
        match origin {
            CandidateOrigin::Manual => Self::Manual,
            CandidateOrigin::Auto => Self::Auto,
            CandidateOrigin::AutoEdited => Self::AutoEdited,
        }
    }
}

pub(in crate::processor) fn strip_quality_words(value: &str) -> String {
    let words: Vec<&str> = value.split_whitespace().collect();
    let mut kept = Vec::with_capacity(words.len());
    for word in words {
        let core = word.trim_matches(|c: char| !c.is_alphanumeric());
        if !core.is_empty() && token_quality(core).is_some() {
            continue;
        }
        kept.push(word);
    }
    if kept.is_empty() {
        value.to_string()
    } else {
        kept.join(" ")
    }
}

fn is_eligible(item: &PlaylistItem) -> bool {
    item.header.xtream_cluster == XtreamCluster::Live && !item.header.item_type.is_local()
}

/// Playlist groups are compared by deunicode + lowercase in the flatten and transform stages; use the
/// same key here so copies land in the group the later stages will merge them into.
fn normalized_group_key(title: &str) -> String { deunicode_string(title).to_lowercase() }

/// Borrowed `(input, stream_id)` key of an eligible live channel, so the catalog pass can deduplicate
/// without allocating a `ChannelMemberRefDto` per channel.
fn item_member_ref_parts(item: &PlaylistItem) -> Option<(&str, &str)> {
    if !is_eligible(item) {
        return None;
    }
    let stream_id = item.header.input_stream_id.as_ref();
    if stream_id.is_empty() {
        return None;
    }
    Some((item.header.input_name.as_ref(), stream_id))
}

pub(in crate::processor) struct GroupCandidate {
    resolved: ResolvedCandidate,
    /// Playlist positions (group index, channel index) of `resolved.entries`.
    positions: Vec<(usize, usize)>,
}

pub(in crate::processor) struct ChannelCopy {
    pub position: (usize, usize),
    /// Index into the catalog records of the first occurrence of this member ref.
    pub member_ref_index: usize,
}

struct GroupSlot {
    id: u32,
    title: Arc<str>,
    xtream_cluster: XtreamCluster,
    had_channels: bool,
    channels: Vec<Option<PlaylistItem>>,
    /// Members that stay visible, by the position they had. They follow what now stands there.
    kept: HashMap<usize, PlaylistItem>,
}

/// Whether `id` has the host-minted managed-channel shape: `plugin:` plus 64 lowercase hex chars.
/// A provider item whose id merely starts with the prefix is not a managed channel.
fn is_host_minted_managed_id(id: &str) -> bool {
    id.strip_prefix(MANAGED_CHANNEL_ID_PREFIX).is_some_and(|hash| {
        hash.len() == 64 && hash.bytes().all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    })
}

/// Natural auto key of a channel and whether the DSL forced it (`channel.header.failover_group`).
/// `None` means the channel opted out (`""`) or has no usable key.
///
/// A forced key of a managed channel is a plugin-owned key. It is opaque, so it is only trimmed and
/// ASCII-lowercased; the DSL normalizer would strip quality tokens and apply user ignore tokens and
/// aliases that the plugin never agreed to.
pub(in crate::processor) fn natural_key_for(
    header: &PlaylistItemHeader,
    config: &FailoverGroupsConfig,
    normalizer: &MatchKeyNormalizer<'_>,
) -> (Option<String>, bool) {
    let (key, dsl_forced) = match header.failover_group.as_deref() {
        Some("") => return (None, false),
        Some(forced) if is_host_minted_managed_id(header.id.as_ref()) => (forced.trim().to_ascii_lowercase(), true),
        Some(forced) => (normalizer.key(forced), true),
        None => (extract_normalized_match_key(header, config.match_by, config.match_as_ascii, Some(normalizer)), false),
    };
    if key.trim().is_empty() {
        (None, dsl_forced)
    } else {
        (Some(key), dsl_forced)
    }
}

/// The metadata of a group member that the group's own metadata can be derived from.
#[derive(Debug, Clone, Copy)]
pub struct MemberMetadata<'a> {
    pub name: &'a str,
    pub title: &'a str,
    pub logo: &'a str,
    pub epg_channel_id: Option<&'a str>,
    pub playlist_group: &'a str,
}

/// Name, logo, EPG id and playlist group of a group as shown to clients.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupMetadata {
    pub name: String,
    pub title: String,
    pub logo: String,
    pub epg_channel_id: Option<String>,
    /// The override, else the playlist group of the representative; `None` when neither is set.
    pub playlist_group: Option<String>,
}

/// Single source of the group metadata rules, shared by processing and the REST preview: an override wins,
/// otherwise the first member (the representative) supplies the value, with the first non-empty logo and
/// non-blank EPG id of the remaining members as fallback. `members` is in member order.
pub fn derive_group_metadata<'a>(
    candidate: &ResolvedCandidate,
    members: impl IntoIterator<Item = MemberMetadata<'a>>,
    name_strip_quality: bool,
) -> GroupMetadata {
    let mut representative: Option<MemberMetadata<'a>> = None;
    let mut first_logo: Option<&str> = None;
    let mut first_epg: Option<&str> = None;
    for (idx, member) in members.into_iter().enumerate() {
        if idx == 0 {
            representative = Some(member);
        }
        if first_logo.is_none() && !member.logo.is_empty() {
            first_logo = Some(member.logo);
        }
        if first_epg.is_none() {
            first_epg = member.epg_channel_id.filter(|epg| !epg.trim().is_empty());
        }
    }

    let (name, title) = match (&candidate.name, representative) {
        (Some(name), _) => (name.clone(), name.clone()),
        (None, Some(rep)) if name_strip_quality => (strip_quality_words(rep.name), strip_quality_words(rep.title)),
        (None, Some(rep)) => (rep.name.to_string(), rep.title.to_string()),
        (None, None) => (String::new(), String::new()),
    };

    let logo = candidate.logo.clone().unwrap_or_else(|| first_logo.unwrap_or_default().to_string());

    let epg_channel_id = candidate.epg_channel_id.clone().or_else(|| {
        let own = representative.and_then(|rep| rep.epg_channel_id);
        first_epg.or(own).map(str::to_string)
    });

    let playlist_group = candidate
        .playlist_group
        .clone()
        .or_else(|| representative.map(|rep| rep.playlist_group).filter(|group| !group.is_empty()).map(str::to_string));

    GroupMetadata { name, title, logo, epg_channel_id, playlist_group }
}

fn is_forced_key_member(
    header: &PlaylistItemHeader,
    group_key: &str,
    config: &FailoverGroupsConfig,
    normalizer: &MatchKeyNormalizer<'_>,
) -> bool {
    if header.failover_group.is_none() {
        return false;
    }
    matches!(natural_key_for(header, config, normalizer), (Some(key), true) if key == group_key)
}

/// Channel number of a group channel: groups whose key is forced through `header.failover_group`
/// keep the first non-zero member `chno` in member order (else 0), whereas automatic and manual
/// groups start at 0 so target numbering assigns their numbers after sorting.
fn derive_group_chno<'a>(
    candidate: &ResolvedCandidate,
    members: impl IntoIterator<Item = &'a PlaylistItemHeader>,
    config: &FailoverGroupsConfig,
    normalizer: &MatchKeyNormalizer<'_>,
) -> u32 {
    if candidate.origin == CandidateOrigin::Manual {
        return 0;
    }
    let mut is_forced = false;
    let mut first_chno = 0;
    for header in members {
        if !is_forced && is_forced_key_member(header, &candidate.key, config, normalizer) {
            is_forced = true;
        }
        if first_chno == 0 && header.chno != 0 {
            first_chno = header.chno;
        }
        if is_forced && first_chno != 0 {
            break;
        }
    }
    if is_forced {
        first_chno
    } else {
        0
    }
}

fn build_group_metadata(
    candidate: &GroupCandidate,
    rep_header: &PlaylistItemHeader,
    snapshot: &HashMap<(usize, usize), PlaylistItem>,
    config: &FailoverGroupsConfig,
    normalizer: &MatchKeyNormalizer<'_>,
    group_uuid: UUIDType,
) -> PlaylistItemHeader {
    let mut group_header = rep_header.clone();
    group_header.uuid = group_uuid;
    group_header.failover_group = None;
    group_header.failover_group_uuid = Some(group_uuid);

    let member_headers = || candidate.positions.iter().filter_map(|pos| snapshot.get(pos)).map(|item| &item.header);
    group_header.chno = derive_group_chno(&candidate.resolved, member_headers(), config, normalizer);
    let derived = derive_group_metadata(
        &candidate.resolved,
        member_headers().map(|header| MemberMetadata {
            name: &header.name,
            title: &header.title,
            logo: &header.logo,
            epg_channel_id: header.epg_channel_id.as_deref(),
            playlist_group: &header.group,
        }),
        config.name_strip_quality,
    );
    group_header.name = shared::utils::unique_arc_str(derived.name);
    group_header.title = shared::utils::unique_arc_str(derived.title);
    group_header.logo = shared::utils::unique_arc_str(derived.logo);
    group_header.epg_channel_id = derived.epg_channel_id.as_deref().map(Internable::intern);

    apply_archive_metadata(&mut group_header, candidate, snapshot);
    group_header
}

fn apply_archive_metadata(
    group_header: &mut PlaylistItemHeader,
    candidate: &GroupCandidate,
    snapshot: &HashMap<(usize, usize), PlaylistItem>,
) {
    let mut has_archive = false;
    let mut max_archive_duration: Option<i32> = None;
    let mut first_archive_catchup: Option<CatchupProperties> = None;
    let mut first_archive_timeshift: Option<Arc<str>> = None;
    let mut first_archive_limit: Option<u32> = None;
    let mut archive_limit_seen = false;

    for pos in &candidate.positions {
        if let Some(item) = snapshot.get(pos) {
            let (member_has_archive, member_duration) =
                archive_info(item.header.additional_properties.as_ref(), item.header.time_shift.as_ref());

            if member_has_archive {
                has_archive = true;
                if let Some(dur) = member_duration.and_then(|days| i32::try_from(days).ok()) {
                    max_archive_duration = Some(max_archive_duration.map_or(dur, |max| max.max(dur)));
                }
                if let Some(StreamProperties::Live(live)) = &item.header.additional_properties {
                    if first_archive_catchup.is_none() && live.catchup.is_some() {
                        first_archive_catchup.clone_from(&live.catchup);
                    }
                    if !archive_limit_seen {
                        archive_limit_seen = true;
                        first_archive_limit = live.catchup_limit;
                    }
                }
                if first_archive_timeshift.is_none() && !item.header.time_shift.trim().is_empty() {
                    first_archive_timeshift = Some(Arc::clone(&item.header.time_shift));
                }
            }
        }
    }

    if has_archive {
        if let Some(ts) = first_archive_timeshift {
            group_header.time_shift = ts;
        } else if let Some(ref catchup) = first_archive_catchup {
            if let Some(ref days) = catchup.days {
                group_header.time_shift = days.clone();
            } else if let Some(dur) = max_archive_duration {
                group_header.time_shift = dur.to_string().intern();
            }
        } else if let Some(dur) = max_archive_duration {
            group_header.time_shift = dur.to_string().intern();
        }

        match &mut group_header.additional_properties {
            Some(StreamProperties::Live(live)) => {
                live.tv_archive = Some(1);
                live.tv_archive_duration = max_archive_duration;
                live.catchup = first_archive_catchup;
                live.catchup_disabled = false;
                live.catchup_limit = first_archive_limit;
            }
            _ => {
                group_header.additional_properties = Some(StreamProperties::Live(Box::new(LiveStreamProperties {
                    name: group_header.name.clone(),
                    category_id: group_header.category_id,
                    stream_id: 0,
                    stream_icon: group_header.logo.clone(),
                    direct_source: "".intern(),
                    custom_sid: None,
                    added: None,
                    stream_type: None,
                    epg_channel_id: group_header.epg_channel_id.clone(),
                    tv_archive: Some(1),
                    tv_archive_duration: max_archive_duration,
                    catchup: first_archive_catchup,
                    catchup_limit: first_archive_limit,
                    is_adult: 0,
                    ..Default::default()
                })));
            }
        }
    }
}

/// Catalog record of an eligible channel from the key the resolution used, so the persisted
/// catalog and the grouping can not diverge.
fn catalog_record(
    header: &PlaylistItemHeader,
    member_ref: ChannelMemberRefDto,
    (natural_key, dsl_forced): (Option<String>, bool),
) -> CatalogRecord {
    CatalogRecord {
        member_ref,
        natural_key: natural_key.as_deref().map(Internable::intern),
        dsl_forced,
        epg_channel_id: header.epg_channel_id.clone(),
        name: Arc::clone(&header.name),
        title: header.get_name(),
        logo: header.logo.clone(),
        playlist_group: header.group.clone(),
        provider_id: header.provider_id_or_default(),
        has_archive: archive_info(header.additional_properties.as_ref(), header.time_shift.as_ref()).0,
    }
}

/// Group candidates, override diagnostics, catalog records (each member ref once),
/// and copies (later rows of already-seen member refs) in playlist order.
pub(in crate::processor) fn collect_group_candidates(
    config: &FailoverGroupsConfig,
    overrides: Option<&TargetFailoverOverridesDto>,
    playlist: &[PlaylistGroup],
) -> (Vec<GroupCandidate>, FailoverOverrideDiagnosticsDto, Vec<CatalogRecord>, Vec<ChannelCopy>) {
    let normalizer = MatchKeyNormalizer::new(&config.match_normalize, config.match_as_ascii);
    let mut positions: Vec<(usize, usize)> = Vec::new();
    let mut member_refs: Vec<ChannelMemberRefDto> = Vec::new();
    let mut natural_keys: Vec<(Option<String>, bool)> = Vec::new();
    let mut seen_members: HashMap<(&str, &str), usize> = HashMap::new();
    let mut copies = Vec::new();

    for (group_idx, group) in playlist.iter().enumerate() {
        if group.xtream_cluster != XtreamCluster::Live {
            continue;
        }
        for (channel_idx, channel) in group.channels.iter().enumerate() {
            let Some((input, stream_id)) = item_member_ref_parts(channel) else {
                continue;
            };
            match seen_members.entry((input, stream_id)) {
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let member_ref_index = member_refs.len();
                    entry.insert(member_ref_index);
                    positions.push((group_idx, channel_idx));
                    member_refs
                        .push(ChannelMemberRefDto { input: input.to_string(), stream_id: stream_id.to_string() });
                    natural_keys.push(natural_key_for(&channel.header, config, &normalizer));
                }
                std::collections::hash_map::Entry::Occupied(entry) => {
                    copies.push(ChannelCopy { position: (group_idx, channel_idx), member_ref_index: *entry.get() });
                }
            }
        }
    }

    let catalog: Vec<CatalogEntry<'_>> = positions
        .iter()
        .zip(&member_refs)
        .zip(&natural_keys)
        .map(|((&(group_idx, channel_idx), member_ref), (natural_key, dsl_forced))| {
            let header = &playlist[group_idx].channels[channel_idx].header;
            CatalogEntry {
                member_ref,
                natural_key: natural_key.as_deref(),
                dsl_forced: *dsl_forced,
                epg_channel_id: header.epg_channel_id.as_deref(),
                name: header.name.as_ref(),
                title: if header.title.is_empty() { header.name.as_ref() } else { header.title.as_ref() },
                playlist_group: header.group.as_ref(),
            }
        })
        .collect();

    let FailoverGroupResolution { candidates, diagnostics } = resolve_failover_groups(config, overrides, &catalog);
    let candidates = candidates
        .into_iter()
        .map(|resolved| GroupCandidate {
            positions: resolved.entries.iter().map(|&entry| positions[entry]).collect(),
            resolved,
        })
        .collect();
    let catalog_records = positions
        .iter()
        .zip(member_refs)
        .zip(natural_keys)
        .map(|((&(group_idx, channel_idx), member_ref), key)| {
            catalog_record(&playlist[group_idx].channels[channel_idx].header, member_ref, key)
        })
        .collect();
    (candidates, diagnostics, catalog_records, copies)
}

fn log_diagnostics(target_name: &str, diagnostics: &FailoverOverrideDiagnosticsDto) {
    if diagnostics.is_empty() {
        return;
    }
    info!(
        "Failover group overrides of target '{target_name}': {} stale auto override(s), {} inactive manual group(s), {} conflicting ref(s), {} unresolved ref(s), {} dissolved auto group(s), {} selector problem(s)",
        diagnostics.stale_auto_overrides.len(),
        diagnostics.inactive_manual_groups.len(),
        diagnostics.conflicting_refs.len(),
        diagnostics.unresolved_refs.len(),
        diagnostics.dissolved.len(),
        diagnostics.selector_reports.iter().filter(|report| report.status != SelectorStatus::Resolved).count()
    );
    debug!("Failover group override diagnostics of target '{target_name}': {diagnostics:?}");
}

fn rebuild_playlist_from_slots(
    slots: Vec<GroupSlot>,
    deferred_placements: Vec<(Arc<str>, PlaylistItem)>,
    playlist: &mut Vec<PlaylistGroup>,
) {
    for slot in slots {
        let mut kept = slot.kept;
        let channels: Vec<PlaylistItem> = slot
            .channels
            .into_iter()
            .enumerate()
            .flat_map(|(position, channel)| channel.into_iter().chain(kept.remove(&position)))
            .collect();
        if channels.is_empty() && slot.had_channels {
            continue;
        }
        playlist.push(PlaylistGroup { id: slot.id, title: slot.title, channels, xtream_cluster: slot.xtream_cluster });
    }

    // Index by (cluster, title) so deferred live group placements never land in a same-titled VOD/Series group.
    let mut group_index: HashMap<(XtreamCluster, Arc<str>), usize> = HashMap::with_capacity(playlist.len());
    for (idx, group) in playlist.iter().enumerate() {
        group_index.entry((group.xtream_cluster, Arc::clone(&group.title))).or_insert(idx);
    }

    for (title, mut item) in deferred_placements {
        let key = (XtreamCluster::Live, Arc::clone(&title));
        if let Some(&idx) = group_index.get(&key) {
            let g = &mut playlist[idx];
            item.header.category_id = g.id;
            item.header.group = Arc::clone(&g.title);
            g.channels.push(item);
        } else {
            let next_id = playlist.iter().map(|g| g.id).max().unwrap_or(0) + 1;
            item.header.category_id = next_id;
            item.header.group = Arc::clone(&title);
            group_index.insert(key, playlist.len());
            playlist.push(PlaylistGroup {
                id: next_id,
                title,
                channels: vec![item],
                xtream_cluster: XtreamCluster::Live,
            });
        }
    }
}

type SlotPos = (usize, usize);

struct MemberSnapshot {
    items: HashMap<SlotPos, PlaylistItem>,
    remaining_uses: HashMap<SlotPos, usize>,
}

impl MemberSnapshot {
    fn capture(candidates: &[GroupCandidate], slots: &[GroupSlot]) -> Self {
        let mut items: HashMap<SlotPos, PlaylistItem> = HashMap::new();
        let mut remaining_uses: HashMap<SlotPos, usize> = HashMap::new();
        for candidate in candidates {
            for &pos in &candidate.positions {
                *remaining_uses.entry(pos).or_insert(0) += 1;
                if let std::collections::hash_map::Entry::Vacant(entry) = items.entry(pos) {
                    if let Some(item) = slots.get(pos.0).and_then(|g| g.channels.get(pos.1)).and_then(Option::as_ref) {
                        entry.insert(item.clone());
                    }
                }
            }
        }
        Self { items, remaining_uses }
    }

    fn take_or_clone(&mut self, pos: SlotPos) -> Option<PlaylistItem> {
        let take_owned = match self.remaining_uses.get_mut(&pos) {
            Some(count) if *count <= 1 => {
                *count = 0;
                true
            }
            Some(count) => {
                *count -= 1;
                false
            }
            None => false,
        };
        if take_owned {
            self.items.remove(&pos)
        } else {
            self.items.get(&pos).cloned()
        }
    }
}

fn apply_group_copies(
    copies: Vec<ChannelCopy>,
    member_to_group: &HashMap<usize, usize>,
    group_headers: &[PlaylistItemHeader],
    placed_in_groups: &mut HashSet<(UUIDType, String)>,
    slots: &mut [GroupSlot],
) {
    for copy in copies {
        let Some(&group_idx) = member_to_group.get(&copy.member_ref_index) else {
            // Copies of ungrouped channels stay unchanged.
            continue;
        };
        let (pos_group, pos_channel) = copy.position;
        let copy_group = slots[pos_group].title.clone();
        let copy_category_id = slots[pos_group].id;
        let group_header = &group_headers[group_idx];
        let group_uuid = group_header.uuid;

        if !placed_in_groups.insert((group_uuid, normalized_group_key(&copy_group))) {
            // Drop copy sitting in the same playlist group as the group channel
            // (or if another copy of the same group is already in this playlist group).
            if let Some(slot) = slots.get_mut(pos_group).and_then(|g| g.channels.get_mut(pos_channel)) {
                *slot = None;
            }
        } else if let Some(slot) = slots.get_mut(pos_group).and_then(|g| g.channels.get_mut(pos_channel)) {
            let mut copy_header = group_header.clone();
            copy_header.uuid = create_alias_uuid(&group_uuid, copy_group.as_ref());
            copy_header.failover_group_uuid = Some(group_uuid);
            copy_header.chno = 0;
            copy_header.category_id = copy_category_id;
            copy_header.group = copy_group;
            if let Some(StreamProperties::Live(live)) = &mut copy_header.additional_properties {
                live.category_id = copy_category_id;
            }
            *slot = Some(PlaylistItem { header: copy_header });
        }
    }
}

/// The uuid of a member that stays visible in the playlist. The member itself keeps its own uuid,
/// because that one leads to the group.
pub(in crate::processor) fn visible_member_uuid(member: &UUIDType) -> UUIDType {
    create_alias_uuid(member, "failover-group|visible-member")
}

fn visible_member(member: &PlaylistItem, is_representative: bool) -> PlaylistItem {
    let mut visible = member.clone();
    visible.header.uuid = visible_member_uuid(&resolve_item_uuid(member).unwrap_or(member.header.uuid));
    // The number of the representative goes to the group channel.
    if is_representative {
        visible.header.chno = 0;
    }
    visible
}

fn materialize_groups(
    candidates: &[GroupCandidate],
    config: &FailoverGroupsConfig,
    target_name: &str,
    mut slots: Vec<GroupSlot>,
    copies: Vec<ChannelCopy>,
    playlist: &mut Vec<PlaylistGroup>,
) -> Vec<PendingFailoverGroup> {
    // Snapshot all candidate members before any slot mutation so later shared groups and metadata
    // derivation read uncorrupted original headers even after earlier groups replace or clear slots.
    let mut snapshot = MemberSnapshot::capture(candidates, &slots);

    let normalizer = MatchKeyNormalizer::new(&config.match_normalize, config.match_as_ascii);
    let mut deferred_placements: Vec<(Arc<str>, PlaylistItem)> = Vec::new();
    let mut pending_groups = Vec::with_capacity(candidates.len());
    let mut member_to_group = HashMap::new();
    let mut group_headers: Vec<PlaylistItemHeader> = Vec::with_capacity(candidates.len());
    let mut placed_in_groups = HashSet::new();
    let mut used_positions: HashSet<SlotPos> = HashSet::new();
    let mut replaced_slots: HashSet<SlotPos> = HashSet::new();

    for candidate in candidates {
        let Some(&rep_pos) = candidate.positions.first() else {
            continue;
        };
        let Some(rep_item) = snapshot.items.get(&rep_pos) else {
            continue;
        };

        let group_uuid = group_uuid(target_name, candidate.resolved.origin, &candidate.resolved.key);
        let group_header =
            build_group_metadata(candidate, &rep_item.header, &snapshot.items, config, &normalizer, group_uuid);

        let dest_group: Arc<str> = candidate
            .resolved
            .playlist_group
            .as_ref()
            .map_or_else(|| slots[rep_pos.0].title.clone(), |s| s.as_str().intern());

        placed_in_groups.insert((group_uuid, normalized_group_key(&dest_group)));

        let mut members = Vec::with_capacity(candidate.positions.len());
        for (&catalog_index, &pos) in candidate.resolved.entries.iter().zip(&candidate.positions) {
            if let Some(mut item) = snapshot.take_or_clone(pos) {
                if config.keep_members && !used_positions.contains(&pos) {
                    if let Some(slot) = slots.get_mut(pos.0) {
                        slot.kept.insert(pos.1, visible_member(&item, pos == rep_pos));
                    }
                }
                // Only the first group keeps the original member uuid; later shared groups alias it
                // so every persisted member virtual id maps to a single group.
                if !used_positions.insert(pos) {
                    if let Some(base) = resolve_item_uuid(&item) {
                        item.header.uuid =
                            create_alias_uuid(&base, &format!("failover-group|{}", candidate.resolved.key));
                    }
                }
                member_to_group.entry(catalog_index).or_insert(group_headers.len());
                members.push(item);
            }
        }

        let mut group_item = PlaylistItem { header: group_header.clone() };

        if let Some(pg_override) = &candidate.resolved.playlist_group {
            deferred_placements.push((pg_override.as_str().intern(), group_item));
        } else if replaced_slots.contains(&rep_pos) {
            deferred_placements.push((Arc::clone(&slots[rep_pos.0].title), group_item));
        } else if let Some(slot_group) = slots.get_mut(rep_pos.0) {
            // The group channel takes the playlist group of the slot it replaces.
            group_item.header.group = Arc::clone(&slot_group.title);
            group_item.header.category_id = slot_group.id;
            if let Some(slot) = slot_group.channels.get_mut(rep_pos.1) {
                *slot = Some(group_item);
                replaced_slots.insert(rep_pos);
            }
        }

        group_headers.push(group_header);

        pending_groups.push(PendingFailoverGroup {
            group_uuid,
            key: candidate.resolved.key.as_str().intern(),
            origin: candidate.resolved.origin.into(),
            policy: candidate.resolved.policy,
            members,
            orphaned: candidate.resolved.unresolved.clone(),
            epg_split: candidate.resolved.epg_split,
        });
    }

    for pos in used_positions {
        if !replaced_slots.contains(&pos) {
            if let Some(slot) = slots.get_mut(pos.0).and_then(|g| g.channels.get_mut(pos.1)) {
                *slot = None;
            }
        }
    }

    // A forced group takes the number of any of its members, and a shared member can stand in
    // several groups, so the numbers are compared once all groups are known.
    let group_chnos: HashSet<u32> = group_headers.iter().map(|header| header.chno).filter(|chno| *chno != 0).collect();
    for member in slots.iter_mut().flat_map(|slot| slot.kept.values_mut()) {
        if group_chnos.contains(&member.header.chno) {
            member.header.chno = 0;
        }
    }

    apply_group_copies(copies, &member_to_group, &group_headers, &mut placed_in_groups, &mut slots);

    rebuild_playlist_from_slots(slots, deferred_placements, playlist);
    pending_groups
}

pub(in crate::processor) fn group_playlist(
    config: &FailoverGroupsConfig,
    overrides: Option<&TargetFailoverOverridesDto>,
    target_name: &str,
    playlist: &mut Vec<PlaylistGroup>,
) -> FailoverGroupBatch {
    if playlist.is_empty() {
        return FailoverGroupBatch { enabled: true, ..FailoverGroupBatch::default() };
    }

    let (candidates, diagnostics, catalog, copies) = collect_group_candidates(config, overrides, playlist);
    log_diagnostics(target_name, &diagnostics);
    if candidates.is_empty() {
        return FailoverGroupBatch { catalog, enabled: true, ..FailoverGroupBatch::default() };
    }

    let slots: Vec<GroupSlot> = playlist
        .drain(..)
        .map(|g| GroupSlot {
            id: g.id,
            title: g.title,
            xtream_cluster: g.xtream_cluster,
            had_channels: !g.channels.is_empty(),
            channels: g.channels.into_iter().map(Some).collect(),
            kept: HashMap::new(),
        })
        .collect();

    let groups = materialize_groups(&candidates, config, target_name, slots, copies, playlist);
    FailoverGroupBatch { groups, catalog, enabled: true, ..FailoverGroupBatch::default() }
}
