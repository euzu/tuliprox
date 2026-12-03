use crate::parser::xmltv::TVGuide;
use shared::{
    error::TuliproxError,
    model::{EpgChannel, PlaylistGroup, UUIDType, XtreamCluster},
};
use std::{collections::HashSet, sync::Arc};
use tuliprox_core::model::ConfigInput;
use tuliprox_repository::{ClusterFiltered, PlaylistSource, SourceCowItems, SourceItemsMut};

/// Plugin-provided EPG for one input slice of one target run.
///
/// The two origins stay separate: input-level bindings are cached with the input and shared between
/// targets, target-level bindings belong to the current run. Injection reads both lists and clones a
/// shared programme at most once; an owned one is moved.
#[derive(Clone, Default)]
pub struct ManagedEpg {
    pub input: Option<Arc<[EpgChannel]>>,
    pub target: Vec<EpgChannel>,
}

impl ManagedEpg {
    pub fn is_empty(&self) -> bool {
        self.target.is_empty() && self.input.as_ref().is_none_or(|channels| channels.is_empty())
    }

    /// Every contributed channel, input-level first.
    pub fn channels(&self) -> impl Iterator<Item = &EpgChannel> {
        self.input.iter().flat_map(|channels| channels.iter()).chain(self.target.iter())
    }
}

pub struct FetchedPlaylist<'a> {
    pub input: &'a ConfigInput,
    pub source: PlaylistSource,
    pub epg: Option<TVGuide>,
    /// Plugin-provided EPG channels (from input/target managed-channel bindings) for this input slice.
    pub managed_epg: ManagedEpg,
}

impl FetchedPlaylist<'_> {
    /// Merge a batch of groups in one indexed pass. Only affects in-memory sources.
    pub fn extend_playlist(&mut self, groups: Vec<PlaylistGroup>) {
        if self.source.is_memory() {
            self.source.extend_playlist(groups);
        }
    }

    pub fn sort_by_provider_ordinal(&mut self) { self.source.sort_by_provider_ordinal(); }

    pub fn is_memory(&self) -> bool { self.source.is_memory() }

    pub fn get_channel_count(&mut self) -> usize { self.source.get_channel_count() }

    pub fn get_cluster_count(&mut self, cluster: XtreamCluster) -> usize { self.source.get_cluster_count(cluster) }

    pub fn get_group_count(&mut self) -> usize { self.source.get_group_count() }

    pub fn items_mut(&mut self) -> ClusterFiltered<SourceItemsMut<'_>> { self.source.items_mut() }

    pub fn items(&mut self) -> ClusterFiltered<SourceCowItems<'_>> { self.source.items() }

    pub fn deduplicate(&mut self, duplicates: &mut HashSet<UUIDType>) { self.source.deduplicate(duplicates); }

    pub fn clone_source(&self) -> Result<PlaylistSource, TuliproxError> { self.source.clone_source() }
}
