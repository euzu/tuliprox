use crate::bplustree::{BPlusTree, BPlusTreeMetadata, BPlusTreeQuery, BPlusTreeUpdate, FlushPolicy};
use chrono::Local;
use log::error;
use serde::{Deserialize, Serialize};
use shared::{
    error::TuliproxError,
    model::{PlaylistItemType, UUIDType, VirtualId},
};
use std::{
    cmp::max,
    collections::HashMap,
    io::Error,
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_core::model::{AppConfig, ConfigTarget};

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct VirtualIdRecord {
    pub virtual_id: VirtualId,
    pub provider_id: u32,
    pub uuid: UUIDType,
    pub item_type: PlaylistItemType,
    pub parent_virtual_id: VirtualId, // only for series to hold series info id.
    pub last_updated: i64,
}

impl VirtualIdRecord {
    pub fn new(
        provider_id: u32,
        virtual_id: VirtualId,
        item_type: PlaylistItemType,
        parent_virtual_id: VirtualId,
        uuid: UUIDType,
    ) -> Self {
        let last_updated = Local::now().timestamp();
        Self { virtual_id, provider_id, uuid, item_type, parent_virtual_id, last_updated }
    }
}

/// Compact in-memory copy of a persisted record, keyed by uuid in [`TargetIdMapping`].
#[derive(Clone, Copy)]
struct MappingEntry {
    virtual_id: VirtualId,
    provider_id: u32,
    parent_virtual_id: VirtualId,
    item_type: PlaylistItemType,
}

/// Helper to get UUID index path from primary path
pub(crate) fn get_uuid_index_path(path: &Path) -> PathBuf { path.with_extension("uuid.db") }

/// Ensure B+tree file exists, creating empty if needed
fn ensure_tree_file<K, V>(path: &Path) -> std::io::Result<()>
where
    K: Ord + Serialize + for<'de> Deserialize<'de> + Clone,
    V: Serialize + for<'de> Deserialize<'de> + Clone,
{
    if !path.exists() {
        BPlusTree::<K, V>::new().store(path)?;
    }
    Ok(())
}

pub struct TargetIdMapping {
    virtual_id_counter: u32,
    // Disk-based handles
    disk_by_virtual_id: BPlusTreeUpdate<VirtualId, VirtualIdRecord>,
    disk_by_uuid: BPlusTreeUpdate<UUIDType, u32>,
    // In-memory working set (always populated)
    by_uuid: HashMap<UUIDType, MappingEntry>,
    // Batch buffers for efficient disk writes
    pending_virtual_id_upserts: HashMap<VirtualId, VirtualIdRecord>,
    pending_uuid_upserts: HashMap<UUIDType, u32>,
    path: PathBuf,
    persist_on_drop: bool,
}

impl TargetIdMapping {
    pub fn new(path: &Path, _use_memory_cache: bool) -> Result<Self, TuliproxError> {
        let uuid_index_path = get_uuid_index_path(path);

        // Ensure both tree files exist
        ensure_tree_file::<u32, VirtualIdRecord>(path)
            .map_err(|e| TuliproxError::Config(format!("Failed to create primary tree at {}: {e}", path.display())))?;
        ensure_tree_file::<UUIDType, u32>(&uuid_index_path).map_err(|e| {
            TuliproxError::Config(format!("Failed to create UUID index at {}: {e}", uuid_index_path.display()))
        })?;

        // Open disk-based update handles
        let mut disk_by_virtual_id = match BPlusTreeUpdate::<VirtualId, VirtualIdRecord>::try_new_with_backoff(path) {
            Ok(tree) => tree,
            Err(e) => {
                error!("Failed to open primary tree at {}: {e}", path.display());
                // Create fresh and try again
                let _ = BPlusTree::<u32, VirtualIdRecord>::new().store(path);
                BPlusTreeUpdate::try_new_with_backoff(path)
                    .map_err(|_| TuliproxError::Config("Failed to create primary tree after retry".to_string()))?
            }
        };

        let mut disk_by_uuid = match BPlusTreeUpdate::<UUIDType, u32>::try_new_with_backoff(&uuid_index_path) {
            Ok(tree) => tree,
            Err(e) => {
                error!("Failed to open UUID index at {}: {e}", uuid_index_path.display());
                // Create fresh and try again
                let _ = BPlusTree::<UUIDType, u32>::new().store(&uuid_index_path);
                BPlusTreeUpdate::try_new_with_backoff(&uuid_index_path)
                    .map_err(|_| TuliproxError::Config("Failed to create UUID index after retry".to_string()))?
            }
        };

        disk_by_virtual_id.set_flush_policy(FlushPolicy::Batch);
        disk_by_uuid.set_flush_policy(FlushPolicy::Batch);

        let mut virtual_id_counter: u32 = 0;

        // Stream the primary tree into one compact map, keyed by uuid.
        let mut by_uuid = HashMap::new();
        match BPlusTreeQuery::<VirtualId, VirtualIdRecord>::try_new(path) {
            Ok(query) => {
                let mut failure = None;
                for entry in query.disk_iter() {
                    match entry {
                        Ok((virtual_id, record)) => {
                            virtual_id_counter = max(virtual_id_counter, virtual_id.get());
                            by_uuid.insert(
                                record.uuid,
                                MappingEntry {
                                    virtual_id: record.virtual_id,
                                    provider_id: record.provider_id,
                                    parent_virtual_id: record.parent_virtual_id,
                                    item_type: record.item_type,
                                },
                            );
                        }
                        Err(err) => {
                            failure = Some(err);
                            break;
                        }
                    }
                }
                if let Some(err) = failure {
                    error!("Failed to read primary tree at {}, starting fresh: {err}", path.display());
                    by_uuid.clear();
                    virtual_id_counter = 0;
                }
            }
            Err(err) => error!("Failed to open primary tree at {}, starting fresh: {err}", path.display()),
        }

        Ok(Self {
            virtual_id_counter,
            disk_by_virtual_id,
            disk_by_uuid,
            by_uuid,
            pending_virtual_id_upserts: HashMap::new(),
            pending_uuid_upserts: HashMap::new(),
            path: path.to_path_buf(),
            persist_on_drop: true,
        })
    }

    /// A staged mapping only persists explicitly before publication.
    pub(crate) fn require_explicit_persist(&mut self) { self.persist_on_drop = false; }

    pub fn get_and_update_virtual_id(
        &mut self,
        uuid: &UUIDType,
        provider_id: u32,
        item_type: PlaylistItemType,
        parent_virtual_id: VirtualId,
    ) -> VirtualId {
        let existing = self.by_uuid.get(uuid).copied();

        match existing {
            None => {
                // New entry: allocate new virtual_id
                self.virtual_id_counter += 1;
                let virtual_id = VirtualId::new(self.virtual_id_counter);
                let record = VirtualIdRecord::new(provider_id, virtual_id, item_type, parent_virtual_id, *uuid);

                // Buffer for disk write
                self.pending_virtual_id_upserts.insert(virtual_id, record);
                self.pending_uuid_upserts.insert(*uuid, virtual_id.get());

                self.by_uuid.insert(*uuid, MappingEntry { virtual_id, provider_id, parent_virtual_id, item_type });

                virtual_id
            }
            Some(entry) => {
                let needs_update = entry.provider_id != provider_id
                    || entry.item_type != item_type
                    || entry.parent_virtual_id != parent_virtual_id;

                if needs_update {
                    let record =
                        VirtualIdRecord::new(provider_id, entry.virtual_id, item_type, parent_virtual_id, *uuid);
                    self.pending_virtual_id_upserts.insert(entry.virtual_id, record);
                    self.by_uuid.insert(
                        *uuid,
                        MappingEntry { virtual_id: entry.virtual_id, provider_id, parent_virtual_id, item_type },
                    );
                }

                entry.virtual_id
            }
        }
    }

    pub fn persist(&mut self) -> Result<(), Error> {
        if self.has_pending_changes() {
            // Flush pending virtual_id upserts
            if !self.pending_virtual_id_upserts.is_empty() {
                let mut batch: Vec<(&VirtualId, &VirtualIdRecord)> = self.pending_virtual_id_upserts.iter().collect();
                batch.sort_by_key(|(k, _)| **k);
                self.disk_by_virtual_id.upsert_batch(&batch)?;
                self.pending_virtual_id_upserts.clear();
            }

            // Flush pending UUID index upserts
            if !self.pending_uuid_upserts.is_empty() {
                let mut batch: Vec<(&UUIDType, &u32)> = self.pending_uuid_upserts.iter().collect();
                batch.sort_by_key(|(k, _)| *k);
                self.disk_by_uuid.upsert_batch(&batch)?;
                self.pending_uuid_upserts.clear();
            }

            // Persist virtual_id_counter via B+Tree header metadata
            self.disk_by_virtual_id
                .set_metadata(&BPlusTreeMetadata::TargetIdMapping(self.virtual_id_counter))
                .map_err(|e| {
                    error!("Failed to write virtual_id_counter to tree header at {}: {e}", self.path.display());
                    e
                })?;

            self.disk_by_virtual_id.commit()?;
            self.disk_by_uuid.commit()?;
        }
        Ok(())
    }

    /// Check if there are pending changes
    pub fn has_pending_changes(&self) -> bool {
        !self.pending_virtual_id_upserts.is_empty() || !self.pending_uuid_upserts.is_empty()
    }

    /// Discards the in-memory batch when target persistence is rejected before
    /// any output is written. This prevents [`Drop`] from committing mapping
    /// changes for a target state that never became client-visible.
    pub(crate) fn discard_unpersisted_changes(&mut self) {
        self.pending_virtual_id_upserts.clear();
        self.pending_uuid_upserts.clear();
    }

    pub fn find_virtual_ids(&self, provider_id: u32) -> Vec<VirtualId> {
        self.by_uuid.values().filter(|entry| entry.provider_id == provider_id).map(|entry| entry.virtual_id).collect()
    }

    pub fn get_virtual_id_by_uuid(&self, uuid: &UUIDType) -> Option<VirtualId> {
        self.by_uuid.get(uuid).map(|entry| entry.virtual_id)
    }

    pub fn get_parent_virtual_id_by_uuid(&self, uuid: &UUIDType) -> Option<VirtualId> {
        self.by_uuid.get(uuid).map(|entry| entry.parent_virtual_id)
    }
}

/// Read-only view of a target's persisted `UUIDType` → virtual id index.
///
/// Lookups are page-level reads against the published index; the full mapping is never
/// materialised, so a caller can resolve a handful of identities without holding an
/// in-memory index for the whole playlist.
pub struct TargetUuidIndex {
    query: BPlusTreeQuery<UUIDType, u32>,
}

impl TargetUuidIndex {
    /// Opens the published UUID index of `target`, or `None` when it has not been written yet.
    pub async fn open(app_config: &Arc<AppConfig>, target: &ConfigTarget) -> Option<Self> {
        let index_path = {
            let config = app_config.config.load();
            let target_path = crate::get_target_storage_path(&config, &target.name)?;
            get_uuid_index_path(&crate::get_target_id_mapping_file(&target_path))
        };
        tokio::task::spawn_blocking(move || {
            BPlusTreeQuery::<UUIDType, u32>::try_new_read_only(&index_path).ok().map(|query| Self { query })
        })
        .await
        .ok()
        .flatten()
    }

    /// Returns the virtual id persisted for `uuid`.
    pub fn virtual_id(&mut self, uuid: &UUIDType) -> Option<u32> { self.query.query(uuid).ok().flatten() }
}

impl Drop for TargetIdMapping {
    fn drop(&mut self) {
        if self.persist_on_drop && self.has_pending_changes() {
            if let Err(err) = self.persist() {
                error!("Failed to persist target id mapping {} err:{err}", self.path.display());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::PlaylistItemType;
    use tempfile::tempdir;

    #[test]
    fn test_disk_only_mode() -> Result<(), TuliproxError> {
        let dir = tempdir().map_err(|_| TuliproxError::Config("Failed to create temp dir".to_string()))?;
        let path = dir.path().join("id_mapping.db");

        // Create mapping in disk-only mode
        let uuid1 = UUIDType::default();
        {
            let mut mapping = TargetIdMapping::new(&path, false)?;
            let vid1 = mapping.get_and_update_virtual_id(&uuid1, 100, PlaylistItemType::Live, VirtualId::default());
            assert_eq!(vid1, VirtualId::new(1));
            mapping.persist().map_err(|_| TuliproxError::Config("Failed to persist mapping".to_string()))?;
        }

        // Reopen and verify persistence
        {
            let mut mapping = TargetIdMapping::new(&path, false)?;
            let vid1_again =
                mapping.get_and_update_virtual_id(&uuid1, 100, PlaylistItemType::Live, VirtualId::default());
            assert_eq!(vid1_again, VirtualId::new(1)); // Should get same virtual_id
        }

        Ok(())
    }

    #[test]
    fn test_memory_cache_mode() -> Result<(), TuliproxError> {
        let dir = tempdir().map_err(|_| TuliproxError::Config("Failed to create temp dir".to_string()))?;
        let path = dir.path().join("id_mapping_mem.db");

        let uuid1 = UUIDType::default();
        {
            let mut mapping = TargetIdMapping::new(&path, false)?;
            let vid1 = mapping.get_and_update_virtual_id(&uuid1, 100, PlaylistItemType::Video, VirtualId::default());
            assert_eq!(vid1, VirtualId::new(1));
            mapping.persist().map_err(|err| TuliproxError::Config(err.to_string()))?;
        }

        // Reopen with memory cache and verify
        {
            let mut mapping = TargetIdMapping::new(&path, true)?;
            let vid1_again =
                mapping.get_and_update_virtual_id(&uuid1, 100, PlaylistItemType::Video, VirtualId::default());
            assert_eq!(vid1_again, VirtualId::new(1));
        }

        Ok(())
    }

    #[tokio::test]
    async fn test_read_only_uuid_index_resolves_published_ids() -> Result<(), TuliproxError> {
        let dir = tempdir().map_err(|_| TuliproxError::Config("Failed to create temp dir".to_string()))?;
        let app_config = crate::test_config::app_config_in(dir.path());
        let target = ConfigTarget::from(&shared::model::ConfigTargetDto {
            name: "uuid-index-target".to_string(),
            ..Default::default()
        });
        let storage = crate::get_target_storage_path(&app_config.config.load(), &target.name).expect("storage path");
        std::fs::create_dir_all(&storage).expect("storage directory");

        let uuid = UUIDType::from_valid_uuid("00000000-0000-4000-8000-000000000042");
        let vid = {
            let mut mapping = TargetIdMapping::new(&crate::get_target_id_mapping_file(&storage), false)?;
            let vid = mapping.get_and_update_virtual_id(&uuid, 7, PlaylistItemType::Live, VirtualId::default());
            mapping.persist().expect("persist target id mapping");
            vid
        };

        let mut index = TargetUuidIndex::open(&app_config, &target).await.expect("published uuid index opens");
        assert_eq!(index.virtual_id(&uuid), Some(vid.get()));
        assert_eq!(index.virtual_id(&UUIDType::from_valid_uuid("00000000-0000-4000-8000-000000000043")), None);
        Ok(())
    }

    fn persist(mapping: &mut TargetIdMapping) -> Result<(), TuliproxError> {
        mapping.persist().map_err(|err| TuliproxError::Config(err.to_string()))
    }

    #[test]
    fn reload_round_trip_restores_mappings_and_counter() -> Result<(), TuliproxError> {
        let dir = tempdir().map_err(|_| TuliproxError::Config("Failed to create temp dir".to_string()))?;
        let path = dir.path().join("id_mapping_round_trip.db");
        let uuid_a = UUIDType::from_valid_uuid("00000000-0000-4000-8000-0000000000a1");
        let uuid_b = UUIDType::from_valid_uuid("00000000-0000-4000-8000-0000000000b2");
        let uuid_c = UUIDType::from_valid_uuid("00000000-0000-4000-8000-0000000000c3");

        let (vid_a, vid_b, vid_c) = {
            let mut mapping = TargetIdMapping::new(&path, false)?;
            let vid_a = mapping.get_and_update_virtual_id(&uuid_a, 10, PlaylistItemType::Live, VirtualId::new(5));
            let vid_b = mapping.get_and_update_virtual_id(&uuid_b, 20, PlaylistItemType::Video, VirtualId::default());
            let vid_c = mapping.get_and_update_virtual_id(&uuid_c, 10, PlaylistItemType::Series, VirtualId::new(2));
            assert_eq!((vid_a, vid_b, vid_c), (VirtualId::new(1), VirtualId::new(2), VirtualId::new(3)));
            persist(&mut mapping)?;
            (vid_a, vid_b, vid_c)
        };

        {
            let mut mapping = TargetIdMapping::new(&path, true)?;
            assert_eq!(mapping.get_virtual_id_by_uuid(&uuid_a), Some(vid_a));
            assert_eq!(mapping.get_virtual_id_by_uuid(&uuid_b), Some(vid_b));
            assert_eq!(mapping.get_virtual_id_by_uuid(&uuid_c), Some(vid_c));
            assert_eq!(mapping.get_parent_virtual_id_by_uuid(&uuid_a), Some(VirtualId::new(5)));
            assert_eq!(mapping.get_parent_virtual_id_by_uuid(&uuid_b), Some(VirtualId::default()));
            assert_eq!(mapping.get_parent_virtual_id_by_uuid(&uuid_c), Some(VirtualId::new(2)));

            let mut provider_10 = mapping.find_virtual_ids(10);
            provider_10.sort_unstable_by_key(|id| id.get());
            assert_eq!(provider_10, vec![vid_a, vid_c]);
            assert_eq!(mapping.find_virtual_ids(20), vec![vid_b]);
            assert_eq!(mapping.find_virtual_ids(30), Vec::<VirtualId>::new());

            let uuid_d = UUIDType::from_valid_uuid("00000000-0000-4000-8000-0000000000d4");
            let vid_d = mapping.get_and_update_virtual_id(&uuid_d, 10, PlaylistItemType::Live, VirtualId::default());
            assert_eq!(vid_d, VirtualId::new(4));
        }

        Ok(())
    }

    #[test]
    fn changed_provider_keeps_virtual_id_and_persists() -> Result<(), TuliproxError> {
        let dir = tempdir().map_err(|_| TuliproxError::Config("Failed to create temp dir".to_string()))?;
        let path = dir.path().join("id_mapping_provider_change.db");
        let uuid = UUIDType::from_valid_uuid("00000000-0000-4000-8000-0000000000e5");

        {
            let mut mapping = TargetIdMapping::new(&path, false)?;
            let vid = mapping.get_and_update_virtual_id(&uuid, 10, PlaylistItemType::Live, VirtualId::default());
            assert_eq!(vid, VirtualId::new(1));
            persist(&mut mapping)?;
        }

        {
            let mut mapping = TargetIdMapping::new(&path, false)?;
            let vid = mapping.get_and_update_virtual_id(&uuid, 77, PlaylistItemType::Live, VirtualId::default());
            assert_eq!(vid, VirtualId::new(1));
            assert_eq!(mapping.find_virtual_ids(10), Vec::<VirtualId>::new());
            assert_eq!(mapping.find_virtual_ids(77), vec![VirtualId::new(1)]);
            persist(&mut mapping)?;
        }

        {
            let mapping = TargetIdMapping::new(&path, false)?;
            assert_eq!(mapping.get_virtual_id_by_uuid(&uuid), Some(VirtualId::new(1)));
            assert_eq!(mapping.find_virtual_ids(10), Vec::<VirtualId>::new());
            assert_eq!(mapping.find_virtual_ids(77), vec![VirtualId::new(1)]);
        }

        Ok(())
    }
}
