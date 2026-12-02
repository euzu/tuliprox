//! A failover guide is evidence about published Xtream Live entries, not about the
//! representative in the current group batch or the guide of another output.
use super::TargetPlaylistPersistOptions;
use crate::{
    xtream_repository::target_publish::XtreamClusterPublication, FailoverGroupRecord, FailoverGroupStore,
    PendingFailoverGroup, PublishedXtreamGroupGuide, PublishedXtreamLiveGuide, TargetIdMapping,
};
use shared::model::{PlaylistGroup, UUIDType, VirtualId, XtreamCluster};
use std::{
    collections::{hash_map::Entry, BTreeMap, BTreeSet, HashMap, HashSet},
    io,
    path::Path,
};
use tuliprox_core::model::TargetOutput;

type GroupGuides = BTreeMap<VirtualId, PublishedXtreamGroupGuide>;

pub(super) enum XtreamGuidePublication<'a> {
    None,
    Retained(GroupGuides),
    FromRows(&'a [PlaylistGroup]),
}

impl<'a> XtreamGuidePublication<'a> {
    /// Called under the target mapping lock, before any output changes.
    pub(super) fn for_output(
        path: &Path,
        output: &TargetOutput,
        rows: &'a [PlaylistGroup],
        options: &TargetPlaylistPersistOptions,
    ) -> io::Result<Self> {
        let has_live =
            rows.iter().flat_map(|g| &g.channels).any(|row| row.header.xtream_cluster == XtreamCluster::Live);
        match XtreamClusterPublication::decide(
            XtreamCluster::Live,
            has_live,
            options.replace_empty_clusters(output, rows),
        ) {
            XtreamClusterPublication::Replace => Ok(Self::FromRows(rows)),
            XtreamClusterPublication::Clear => Ok(Self::None),
            XtreamClusterPublication::Retain => match FailoverGroupStore::read_meta(path) {
                Ok(meta) => Ok(Self::Retained(meta.xtream_group_guides)),
                // No evidence to carry over. A later Live replacement can establish it again.
                Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(Self::None),
                Err(error) => Err(error),
            },
        }
    }

    pub(super) fn include_retained_groups(
        &self,
        pending: &[PendingFailoverGroup],
        mapping: &TargetIdMapping,
        published: &mut HashSet<UUIDType>,
    ) {
        let Self::Retained(guides) = self else { return };
        for group in pending {
            if let Some(vid) = mapping.get_virtual_id_by_uuid(&group.group_uuid) {
                if guides.get(&vid).is_some_and(|guide| guide.entries.contains(&vid)) {
                    published.insert(group.group_uuid);
                }
            }
        }
    }

    pub(super) fn for_groups(
        self,
        groups: &[FailoverGroupRecord],
        aliases: &mut Vec<(VirtualId, VirtualId)>,
    ) -> GroupGuides {
        if groups.is_empty() || matches!(self, Self::None) {
            return GroupGuides::new();
        }
        let mut owners: HashMap<_, _> = groups.iter().map(|g| (g.group_vid, g.group_vid)).collect();
        for &(alias, group) in aliases.iter() {
            if owners.get(&group) == Some(&group) {
                owners.insert(alias, group);
            }
        }
        match self {
            Self::None => GroupGuides::new(),
            Self::FromRows(rows) => guides_from_live_rows(rows, owners),
            Self::Retained(mut guides) => {
                guides.retain(|group, guide| {
                    if owners.get(group) != Some(group) {
                        return false;
                    }
                    guide.entries.retain(|vid| match owners.entry(*vid) {
                        Entry::Occupied(owner) => owner.get() == group,
                        Entry::Vacant(owner) => {
                            // A retained favourite still exists even if this refresh didn't supply it.
                            aliases.push((*vid, *group));
                            owner.insert(*group);
                            true
                        }
                    });
                    !guide.entries.is_empty()
                });
                guides
            }
        }
    }
}

/// The last Live row for a VID wins in the writer. Only those surviving rows establish
/// publication; any one of the group's copies carries its shared guide ID.
fn guides_from_live_rows(playlist: &[PlaylistGroup], mut owners: HashMap<VirtualId, VirtualId>) -> GroupGuides {
    let mut guides = GroupGuides::new();
    for row in playlist.iter().rev().flat_map(|g| g.channels.iter().rev()).map(|item| &item.header) {
        if row.xtream_cluster != XtreamCluster::Live {
            continue;
        }
        let Some(group) = owners.remove(&row.virtual_id) else { continue };
        if row.failover_group_uuid.is_some() && row.item_type.is_live() {
            let published = guides.entry(group).or_insert_with(|| PublishedXtreamGroupGuide {
                guide: row
                    .epg_channel_id
                    .clone()
                    .map_or(PublishedXtreamLiveGuide::WithoutId, PublishedXtreamLiveGuide::Id),
                entries: BTreeSet::new(),
            });
            published.entries.insert(row.virtual_id);
        }
        if owners.is_empty() {
            break;
        }
    }
    guides
}
