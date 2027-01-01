use crate::{storage_const, BPlusTree, BPlusTreeQuery, BPlusTreeUpdate};
use arc_swap::ArcSwap;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use shared::model::{
    InputAccountSlotDto, ProviderAccountIdentity, ProviderAccountInfoSource, ProviderAccountMismatchEvent,
    ProxyUserStatus,
};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_core::model::{clamp_max_connections, ConfigInput, ConfigInputFlags, SourcesConfig};

pub type ProviderAccountInfoKey = (String, String);
pub type ProviderAccountInfoSnapshot = BTreeMap<ProviderAccountInfoKey, StoredProviderAccountInfo>;

pub const ALIAS_CHECK_INTERVAL_SECS: i64 = 86_400;

#[must_use]
pub const fn is_alias_check_due(last_check_at: Option<i64>, now: i64) -> bool {
    match last_check_at {
        None => true,
        Some(last) => now.saturating_sub(last) >= ALIAS_CHECK_INTERVAL_SECS,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProviderAccountMismatchSnapshot {
    #[serde(default)]
    pub configured_max_connections: u16,
    #[serde(default)]
    pub provider_max_connections: Option<u16>,
}

// Positional MessagePack: keep field order stable, append new fields at the end
// with #[serde(default)], and never use skip_serializing_if.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct StoredProviderAccountInfo {
    #[serde(default)]
    pub identity_hash: String,
    #[serde(default)]
    pub status: Option<ProxyUserStatus>,
    #[serde(default)]
    pub exp_date: Option<i64>,
    #[serde(default)]
    pub max_connections: Option<u16>,
    #[serde(default)]
    pub active_connections: Option<u32>,
    #[serde(default)]
    pub source: Option<ProviderAccountInfoSource>,
    #[serde(default)]
    pub observed_at: Option<i64>,
    #[serde(default)]
    pub last_check_at: Option<i64>,
    #[serde(default)]
    pub last_check_error: Option<String>,
    #[serde(default)]
    pub last_notified_mismatch: Option<ProviderAccountMismatchSnapshot>,
}

#[derive(Debug, Clone, Copy)]
pub struct ProviderAccountObservationCommit {
    pub status: Option<ProxyUserStatus>,
    pub exp_date: Option<i64>,
    pub max_connections: Option<u16>,
    pub active_connections: Option<u32>,
    pub source: ProviderAccountInfoSource,
    pub observed_at: i64,
}

impl ProviderAccountObservationCommit {
    const fn is_empty(&self) -> bool {
        self.status.is_none()
            && self.exp_date.is_none()
            && self.max_connections.is_none()
            && self.active_connections.is_none()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitObservationOutcome {
    pub committed: bool,
    pub mismatch_event: Option<ProviderAccountMismatchEvent>,
    pub effective_limit_changed: bool,
}

struct StoreInner {
    path: PathBuf,
    tree: BPlusTreeUpdate<ProviderAccountInfoKey, StoredProviderAccountInfo>,
}

pub struct ProviderAccountInfoStore {
    inner: Mutex<Option<StoreInner>>,
    snapshot: Arc<ArcSwap<ProviderAccountInfoSnapshot>>,
}

pub fn get_provider_account_info_path(storage_dir: &str) -> PathBuf {
    Path::new(storage_dir).join(storage_const::FILE_PROVIDER_ACCOUNT_INFO)
}

pub fn provider_account_identity_hash(identity: ProviderAccountIdentity) -> String { identity.to_string() }

/// The latest alias check of every account, keyed by identity hash. An account counts as checked under
/// whatever input or alias name the login was recorded.
pub fn alias_check_times(snapshot: &ProviderAccountInfoSnapshot) -> HashMap<&str, i64> {
    let mut times = HashMap::new();
    for record in snapshot.values() {
        if let Some(checked_at) = record.last_check_at {
            let latest = times.entry(record.identity_hash.as_str()).or_insert(checked_at);
            *latest = checked_at.max(*latest);
        }
    }
    times
}

pub fn provider_max_connections_for_account(
    snapshot: &ProviderAccountInfoSnapshot,
    input_name: &str,
    account_name: &str,
    identity: ProviderAccountIdentity,
) -> Option<u16> {
    if snapshot.is_empty() {
        return None;
    }
    let expected_hash = provider_account_identity_hash(identity);
    let key = (input_name.to_string(), account_name.to_string());
    snapshot.get(&key).filter(|record| record.identity_hash == expected_hash).and_then(|record| record.max_connections)
}

fn ensure_tree_file(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if !path.exists() {
        BPlusTree::<ProviderAccountInfoKey, StoredProviderAccountInfo>::new().store(path)?;
    }
    Ok(())
}

fn open_tree_and_load(
    path: &Path,
) -> io::Result<(BPlusTreeUpdate<ProviderAccountInfoKey, StoredProviderAccountInfo>, ProviderAccountInfoSnapshot)> {
    ensure_tree_file(path)?;
    let query = BPlusTreeQuery::<ProviderAccountInfoKey, StoredProviderAccountInfo>::try_new(path)?;
    let mut snapshot = BTreeMap::new();
    for entry in query.disk_iter() {
        let (key, value) = entry?;
        snapshot.insert(key, value);
    }
    let tree = BPlusTreeUpdate::<ProviderAccountInfoKey, StoredProviderAccountInfo>::try_new_with_backoff(path)?;
    Ok((tree, snapshot))
}

fn resolve_account_slot<'a>(
    sources: &'a SourcesConfig,
    input_name: Option<&str>,
    account_name: &str,
    identity: ProviderAccountIdentity,
) -> Option<(&'a ConfigInput, InputAccountSlotDto<'a>)> {
    if let Some(target_input) = input_name {
        let input = sources.inputs.iter().find(|input| input.name.as_ref() == target_input)?;
        let slot = input.account_slots().find(|slot| slot.name.as_ref() == account_name)?;
        let slot_identity = ProviderAccountIdentity::new(slot.url, slot.username, slot.password);
        return (slot_identity == identity).then_some((input.as_ref(), slot));
    }
    for input in &sources.inputs {
        for slot in input.account_slots() {
            if slot.name.as_ref() == account_name {
                let slot_identity = ProviderAccountIdentity::new(slot.url, slot.username, slot.password);
                if slot_identity == identity {
                    return Some((input.as_ref(), slot));
                }
            }
        }
    }
    None
}

fn evaluate_mismatch(
    configured_max_connections: u16,
    provider_max_connections: Option<u16>,
) -> Option<ProviderAccountMismatchSnapshot> {
    let positive_provider_max = provider_max_connections.filter(|&max| max >= 1)?;
    (positive_provider_max != configured_max_connections).then_some(ProviderAccountMismatchSnapshot {
        configured_max_connections,
        provider_max_connections: Some(positive_provider_max),
    })
}

fn format_mismatch_message(input_name: &str, account_name: &str, mismatch: &ProviderAccountMismatchSnapshot) -> String {
    let provider_max = mismatch.provider_max_connections.unwrap_or(0);
    format!(
        "Provider account {input_name}/{account_name} differs from config: max_connections configured={}, provider={provider_max}",
        mismatch.configured_max_connections
    )
}

impl ProviderAccountInfoStore {
    pub fn in_memory() -> Self {
        Self { inner: Mutex::new(None), snapshot: Arc::new(ArcSwap::from_pointee(BTreeMap::new())) }
    }

    pub fn open(storage_dir: &str) -> io::Result<Self> {
        if storage_dir.trim().is_empty() {
            return Ok(Self::in_memory());
        }
        let path = get_provider_account_info_path(storage_dir);
        let (tree, snapshot) = open_tree_and_load(&path)?;
        Ok(Self {
            inner: Mutex::new(Some(StoreInner { path, tree })),
            snapshot: Arc::new(ArcSwap::from_pointee(snapshot)),
        })
    }

    pub fn open_or_in_memory(storage_dir: &str) -> Self {
        match Self::open(storage_dir) {
            Ok(store) => store,
            Err(err) => {
                log::warn!(
                    "Failed to open provider account info store in '{storage_dir}': {err}; using in-memory store"
                );
                Self::in_memory()
            }
        }
    }

    pub fn reopen(&self, storage_dir: &str) -> io::Result<()> {
        let mut guard = self.inner.lock();
        if storage_dir.trim().is_empty() {
            *guard = None;
            self.snapshot.store(Arc::new(BTreeMap::new()));
            return Ok(());
        }
        let path = get_provider_account_info_path(storage_dir);
        if guard.as_ref().is_some_and(|inner| inner.path == path) {
            return Ok(());
        }
        let (tree, snapshot) = open_tree_and_load(&path)?;
        *guard = Some(StoreInner { path, tree });
        self.snapshot.store(Arc::new(snapshot));
        Ok(())
    }

    /// Whether records are written to disk and survive a restart.
    pub fn is_persistent(&self) -> bool { self.inner.lock().is_some() }

    pub fn snapshot(&self) -> Arc<ProviderAccountInfoSnapshot> { self.snapshot.load_full() }

    pub fn snapshot_handle(&self) -> Arc<ArcSwap<ProviderAccountInfoSnapshot>> { Arc::clone(&self.snapshot) }

    pub fn get(&self, input_name: &str, account_name: &str) -> Option<StoredProviderAccountInfo> {
        let key = (input_name.to_string(), account_name.to_string());
        self.snapshot.load().get(&key).cloned()
    }

    /// Read-modify-write of one account record under the store lock.
    ///
    /// `sources` is loaded only after the lock is held. A reload publishes its sources before it prunes, so
    /// a late write either lands before the prune and is removed by it, or no longer resolves the account.
    fn mutate_account_record<T>(
        &self,
        sources: &ArcSwap<SourcesConfig>,
        input_name: Option<&str>,
        account_name: &str,
        identity: ProviderAccountIdentity,
        mutate: impl FnOnce(
            &ConfigInput,
            InputAccountSlotDto<'_>,
            String,
            Option<StoredProviderAccountInfo>,
        ) -> Option<(StoredProviderAccountInfo, T)>,
    ) -> io::Result<Option<T>> {
        let mut guard = self.inner.lock();
        let sources = sources.load_full();
        let Some((input, slot)) = resolve_account_slot(&sources, input_name, account_name, identity) else {
            return Ok(None);
        };
        let key = (input.name.to_string(), slot.name.to_string());
        let identity_hash = provider_account_identity_hash(identity);
        let existing = if let Some(inner) = guard.as_mut() {
            inner.tree.query(&key).map_err(|err| io::Error::other(err.to_string()))?
        } else {
            self.snapshot.load().get(&key).cloned()
        };

        let Some((record, result)) = mutate(input, slot, identity_hash, existing) else {
            return Ok(None);
        };

        if let Some(inner) = guard.as_mut() {
            inner.tree.upsert(&key, &record)?;
        }
        let mut next_snapshot = (**self.snapshot.load()).clone();
        next_snapshot.insert(key, record);
        self.snapshot.store(Arc::new(next_snapshot));

        Ok(Some(result))
    }

    pub fn mark_alias_check_attempt(
        &self,
        sources: &ArcSwap<SourcesConfig>,
        input_name: &str,
        account_name: &str,
        identity: ProviderAccountIdentity,
        checked_at: i64,
    ) -> io::Result<bool> {
        let updated = self.mutate_account_record(
            sources,
            Some(input_name),
            account_name,
            identity,
            |_, slot, identity_hash, existing| {
                if slot.is_root {
                    return None;
                }
                let mut record = match existing {
                    Some(prev) if prev.identity_hash == identity_hash => prev,
                    _ => StoredProviderAccountInfo { identity_hash, ..StoredProviderAccountInfo::default() },
                };
                let snapshot = self.snapshot.load();
                let last_check_at = alias_check_times(&snapshot).get(record.identity_hash.as_str()).copied();
                if !is_alias_check_due(last_check_at, checked_at) {
                    return None;
                }
                record.last_check_at = Some(checked_at);
                Some((record, ()))
            },
        )?;
        Ok(updated.is_some())
    }

    pub fn record_alias_check_error(
        &self,
        sources: &ArcSwap<SourcesConfig>,
        input_name: &str,
        account_name: &str,
        identity: ProviderAccountIdentity,
        error: String,
    ) -> io::Result<bool> {
        let updated = self.mutate_account_record(
            sources,
            Some(input_name),
            account_name,
            identity,
            |_, slot, identity_hash, existing| {
                if slot.is_root {
                    return None;
                }
                let mut record = existing.filter(|prev| prev.identity_hash == identity_hash)?;
                record.last_check_error = Some(error);
                Some((record, ()))
            },
        )?;
        Ok(updated.is_some())
    }

    pub fn commit_observation(
        &self,
        sources: &ArcSwap<SourcesConfig>,
        input_name: Option<&str>,
        account_name: &str,
        identity: ProviderAccountIdentity,
        observation: ProviderAccountObservationCommit,
    ) -> io::Result<CommitObservationOutcome> {
        // Nothing was observed: keep the old values, their age and the last check error.
        if observation.is_empty() {
            return Ok(CommitObservationOutcome::default());
        }
        let outcome = self.mutate_account_record(
            sources,
            input_name,
            account_name,
            identity,
            |input, slot, identity_hash, existing| {
                let configured_max = slot.max_connections;
                let auto_lower = input
                    .options
                    .as_ref()
                    .is_some_and(|opts| opts.flags.contains(ConfigInputFlags::AutoLowerMaxConnections));

                let (mut record, prev_effective_max) = match existing {
                    Some(prev) if prev.identity_hash == identity_hash => {
                        let prev_effective = clamp_max_connections(configured_max, prev.max_connections, auto_lower);
                        (prev, prev_effective)
                    }
                    _ => (
                        StoredProviderAccountInfo { identity_hash, ..StoredProviderAccountInfo::default() },
                        configured_max,
                    ),
                };

                record.status = observation.status.or(record.status);
                record.exp_date = observation.exp_date.or(record.exp_date);
                record.max_connections = observation.max_connections.or(record.max_connections);
                // A live count: an older one says nothing about now.
                record.active_connections = observation.active_connections;
                record.source = Some(observation.source);
                record.observed_at = Some(observation.observed_at);
                record.last_check_error = None;

                let current_mismatch = evaluate_mismatch(configured_max, record.max_connections);
                let mismatch_event = match &current_mismatch {
                    Some(mismatch) if record.last_notified_mismatch.as_ref() != Some(mismatch) => {
                        let message = format_mismatch_message(&input.name, slot.name, mismatch);
                        record.last_notified_mismatch = Some(mismatch.clone());
                        Some(ProviderAccountMismatchEvent {
                            input_name: input.name.to_string(),
                            account_name: slot.name.to_string(),
                            configured_max_connections: configured_max,
                            provider_max_connections: record.max_connections,
                            source: observation.source,
                            message,
                        })
                    }
                    Some(_) => None,
                    None => {
                        record.last_notified_mismatch = None;
                        None
                    }
                };

                let new_effective_max = clamp_max_connections(configured_max, record.max_connections, auto_lower);
                let effective_limit_changed = new_effective_max != prev_effective_max;

                Some((record, CommitObservationOutcome { committed: true, mismatch_event, effective_limit_changed }))
            },
        )?;

        Ok(outcome.unwrap_or_default())
    }

    /// Removes records of accounts that the current sources no longer contain. Call it after new sources
    /// are published. The alias check time follows an account that moved to another input or alias name.
    pub fn prune_for_sources(&self, sources: &ArcSwap<SourcesConfig>) -> io::Result<usize> {
        let mut guard = self.inner.lock();
        let sources = sources.load_full();
        let mut valid: BTreeMap<ProviderAccountInfoKey, String> = BTreeMap::new();
        for input in &sources.inputs {
            for slot in input.account_slots() {
                let identity = ProviderAccountIdentity::new(slot.url, slot.username, slot.password);
                valid.insert((input.name.to_string(), slot.name.to_string()), provider_account_identity_hash(identity));
            }
        }

        let mut next_snapshot = (**self.snapshot.load()).clone();
        let to_remove: Vec<ProviderAccountInfoKey> = next_snapshot
            .iter()
            .filter(|(key, record)| valid.get(*key).is_none_or(|expected| record.identity_hash != *expected))
            .map(|(key, _)| key.clone())
            .collect();
        if to_remove.is_empty() {
            return Ok(0);
        }
        // Take all retired records out first: two accounts may have swapped their names.
        let retired: Vec<StoredProviderAccountInfo> =
            to_remove.iter().filter_map(|key| next_snapshot.remove(key)).collect();
        let mut moved: BTreeSet<ProviderAccountInfoKey> = BTreeSet::new();
        for record in retired {
            let Some(checked_at) = record.last_check_at else { continue };
            let Some(key) = valid.iter().find_map(|(key, hash)| (*hash == record.identity_hash).then_some(key)) else {
                continue;
            };
            let target = next_snapshot.entry(key.clone()).or_insert_with(|| StoredProviderAccountInfo {
                identity_hash: record.identity_hash,
                ..StoredProviderAccountInfo::default()
            });
            target.last_check_at = target.last_check_at.max(Some(checked_at));
            moved.insert(key.clone());
        }
        if let Some(inner) = guard.as_mut() {
            // Write the moved times before deleting, so a failure in between keeps them.
            for key in &moved {
                if let Some(record) = next_snapshot.get(key) {
                    inner.tree.upsert(key, record)?;
                }
            }
            let refs: Vec<&ProviderAccountInfoKey> = to_remove.iter().filter(|key| !moved.contains(*key)).collect();
            if !refs.is_empty() {
                inner.tree.delete_batch(&refs)?;
            }
        }
        let removed = to_remove.len();
        self.snapshot.store(Arc::new(next_snapshot));
        Ok(removed)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        get_provider_account_info_path, provider_account_identity_hash, provider_max_connections_for_account,
        ProviderAccountInfoKey, ProviderAccountInfoStore, ProviderAccountMismatchSnapshot,
        ProviderAccountObservationCommit, StoredProviderAccountInfo,
    };
    use crate::{BPlusTree, BPlusTreeUpdate};
    use arc_swap::ArcSwap;
    use serde::{Deserialize, Serialize};
    use shared::model::{ProviderAccountIdentity, ProviderAccountInfoSource, ProxyUserStatus};
    use std::sync::Arc;
    use tempfile::tempdir;
    use tuliprox_core::model::{ConfigInput, ConfigInputAlias, SourcesConfig};

    fn sample_sources(
        input_name: &str,
        url: &str,
        username: &str,
        password: &str,
        max_connections: u16,
        exp_date: Option<i64>,
        aliases: Vec<ConfigInputAlias>,
    ) -> ArcSwap<SourcesConfig> {
        let input = Arc::new(ConfigInput {
            name: Arc::from(input_name),
            url: url.to_string(),
            username: Some(username.to_string()),
            password: Some(password.to_string()),
            max_connections,
            exp_date,
            aliases: if aliases.is_empty() { None } else { Some(aliases) },
            enabled: true,
            ..ConfigInput::default()
        });
        ArcSwap::from_pointee(SourcesConfig { inputs: vec![input], ..SourcesConfig::default() })
    }

    fn sample_alias(name: &str, url: &str, username: &str, password: &str, max_connections: u16) -> ConfigInputAlias {
        ConfigInputAlias {
            id: 2,
            name: Arc::from(name),
            url: url.to_string(),
            username: Some(username.to_string()),
            password: Some(password.to_string()),
            priority: 0,
            max_connections,
            exp_date: None,
            enabled: true,
            account_disabled_reason: None,
            stalker: None,
        }
    }

    fn commit_obs(
        status: Option<ProxyUserStatus>,
        exp_date: Option<i64>,
        max_connections: Option<u16>,
        active_connections: Option<u32>,
        source: ProviderAccountInfoSource,
        observed_at: i64,
    ) -> ProviderAccountObservationCommit {
        ProviderAccountObservationCommit { status, exp_date, max_connections, active_connections, source, observed_at }
    }

    #[test]
    fn store_round_trip_and_reopen_preserves_records_without_cleartext_password() {
        let dir = tempdir().expect("tempdir");
        let storage_dir = dir.path().to_string_lossy().to_string();
        let sources =
            sample_sources("prov-a", "http://example.com", "alice", "super-secret-pass", 5, Some(2_000), vec![]);
        let identity = ProviderAccountIdentity::new("http://example.com", Some("alice"), Some("super-secret-pass"));

        {
            let store = ProviderAccountInfoStore::open(&storage_dir).expect("open store");
            let outcome = store
                .commit_observation(
                    &sources,
                    Some("prov-a"),
                    "prov-a",
                    identity,
                    commit_obs(
                        Some(ProxyUserStatus::Active),
                        Some(2_000),
                        Some(5),
                        Some(2),
                        ProviderAccountInfoSource::PlaylistLogin,
                        1_700_000_000,
                    ),
                )
                .expect("commit");
            assert!(outcome.committed);
            assert!(outcome.mismatch_event.is_none());
        }

        let reopened = ProviderAccountInfoStore::open(&storage_dir).expect("reopen store");
        let record = reopened.get("prov-a", "prov-a").expect("persisted record");
        assert_eq!(record.identity_hash, provider_account_identity_hash(identity));
        assert!(!record.identity_hash.contains("super-secret-pass"));
        assert_eq!(record.status, Some(ProxyUserStatus::Active));
        assert_eq!(record.exp_date, Some(2_000));
        assert_eq!(record.max_connections, Some(5));
        assert_eq!(record.active_connections, Some(2));
        assert_eq!(record.source, Some(ProviderAccountInfoSource::PlaylistLogin));
        assert_eq!(record.observed_at, Some(1_700_000_000));
        assert_eq!(provider_max_connections_for_account(&reopened.snapshot(), "prov-a", "prov-a", identity), Some(5));
    }

    #[test]
    fn decodes_legacy_record_written_with_fewer_trailing_fields() {
        #[derive(Serialize, Deserialize)]
        struct LegacyRecordV1 {
            identity_hash: String,
            status: Option<ProxyUserStatus>,
            exp_date: Option<i64>,
            max_connections: Option<u16>,
        }

        let dir = tempdir().expect("tempdir");
        let storage_dir = dir.path().to_string_lossy().to_string();
        let db_path = get_provider_account_info_path(&storage_dir);
        let key: ProviderAccountInfoKey = ("prov-a".to_string(), "prov-a".to_string());
        let identity = ProviderAccountIdentity::new("http://example.com", Some("alice"), Some("pass"));
        let legacy = LegacyRecordV1 {
            identity_hash: provider_account_identity_hash(identity),
            status: Some(ProxyUserStatus::Trial),
            exp_date: Some(1_900_000_000),
            max_connections: Some(3),
        };

        let mut tree = BPlusTree::<ProviderAccountInfoKey, LegacyRecordV1>::new();
        tree.insert(key.clone(), legacy);
        tree.store(&db_path).expect("write legacy db");

        // Also ensure BPlusTreeUpdate can decode and reopen through ProviderAccountInfoStore.
        let mut updater = BPlusTreeUpdate::<ProviderAccountInfoKey, StoredProviderAccountInfo>::try_new(&db_path)
            .expect("open updater");
        let direct = updater.query(&key).expect("query").expect("present");
        assert_eq!(direct.identity_hash, provider_account_identity_hash(identity));
        assert_eq!(direct.status, Some(ProxyUserStatus::Trial));
        assert_eq!(direct.exp_date, Some(1_900_000_000));
        assert_eq!(direct.max_connections, Some(3));
        assert_eq!(direct.active_connections, None);
        assert_eq!(direct.source, None);
        assert_eq!(direct.observed_at, None);
        assert_eq!(direct.last_check_at, None);
        assert_eq!(direct.last_check_error, None);
        assert_eq!(direct.last_notified_mismatch, None);
        drop(updater);

        let store = ProviderAccountInfoStore::open(&storage_dir).expect("open store");
        assert_eq!(store.get("prov-a", "prov-a"), Some(direct));
    }

    #[test]
    fn identity_change_resets_record_before_writing_new_observation() {
        let dir = tempdir().expect("tempdir");
        let storage_dir = dir.path().to_string_lossy().to_string();
        let db_path = get_provider_account_info_path(&storage_dir);
        let old_identity = ProviderAccountIdentity::new("http://example.com", Some("alice"), Some("old-pass"));
        let key = ("prov-a".to_string(), "prov-a".to_string());

        let old_record = StoredProviderAccountInfo {
            identity_hash: provider_account_identity_hash(old_identity),
            status: Some(ProxyUserStatus::Banned),
            exp_date: Some(1_000),
            max_connections: Some(2),
            active_connections: Some(2),
            source: Some(ProviderAccountInfoSource::AliasCheck),
            observed_at: Some(500),
            last_check_at: Some(600),
            last_check_error: Some("previous error".to_string()),
            last_notified_mismatch: Some(ProviderAccountMismatchSnapshot {
                configured_max_connections: 5,
                provider_max_connections: Some(2),
            }),
        };
        let mut tree = BPlusTree::<ProviderAccountInfoKey, StoredProviderAccountInfo>::new();
        tree.insert(key, old_record);
        tree.store(&db_path).expect("seed old record");

        let store = ProviderAccountInfoStore::open(&storage_dir).expect("open store");
        let new_sources = sample_sources("prov-a", "http://example.com", "alice", "new-pass", 5, None, vec![]);
        let new_identity = ProviderAccountIdentity::new("http://example.com", Some("alice"), Some("new-pass"));

        let outcome = store
            .commit_observation(
                &new_sources,
                None,
                "prov-a",
                new_identity,
                commit_obs(None, None, None, Some(1), ProviderAccountInfoSource::PlaylistLogin, 900),
            )
            .expect("commit");
        assert!(outcome.committed);
        assert!(outcome.mismatch_event.is_none());

        let updated = store.get("prov-a", "prov-a").expect("updated record");
        assert_eq!(updated.identity_hash, provider_account_identity_hash(new_identity));
        assert_eq!(updated.status, None);
        assert_eq!(updated.exp_date, None);
        assert_eq!(updated.max_connections, None);
        assert_eq!(updated.active_connections, Some(1));
        assert_eq!(updated.source, Some(ProviderAccountInfoSource::PlaylistLogin));
        assert_eq!(updated.observed_at, Some(900));
        assert_eq!(updated.last_check_at, None);
        assert_eq!(updated.last_check_error, None);
        assert_eq!(updated.last_notified_mismatch, None);
    }

    #[test]
    fn unknown_account_is_ignored_and_prune_removes_deleted_inputs_and_aliases() {
        let dir = tempdir().expect("tempdir");
        let storage_dir = dir.path().to_string_lossy().to_string();
        let store = ProviderAccountInfoStore::open(&storage_dir).expect("open store");

        let alias_a = sample_alias("alias-a", "http://example.com", "u2", "p2", 2);
        let alias_b = sample_alias("alias-b", "http://example.com", "u3", "p3", 2);
        let sources =
            sample_sources("prov-a", "http://example.com", "u1", "p1", 2, None, vec![alias_a.clone(), alias_b]);

        let unknown = ProviderAccountIdentity::new("http://example.com", Some("ghost"), Some("pass"));
        let ignored = store
            .commit_observation(
                &sources,
                None,
                "ghost",
                unknown,
                commit_obs(
                    Some(ProxyUserStatus::Active),
                    None,
                    Some(1),
                    None,
                    ProviderAccountInfoSource::PlaylistLogin,
                    10,
                ),
            )
            .expect("commit unknown");
        assert!(!ignored.committed);
        assert!(store.snapshot().is_empty());

        for (acct, user, pass) in [("prov-a", "u1", "p1"), ("alias-a", "u2", "p2"), ("alias-b", "u3", "p3")] {
            let id = ProviderAccountIdentity::new("http://example.com", Some(user), Some(pass));
            let res = store
                .commit_observation(
                    &sources,
                    Some("prov-a"),
                    acct,
                    id,
                    commit_obs(
                        Some(ProxyUserStatus::Active),
                        None,
                        Some(2),
                        None,
                        ProviderAccountInfoSource::Panel,
                        20,
                    ),
                )
                .expect("commit");
            assert!(res.committed);
        }
        assert_eq!(store.snapshot().len(), 3);

        // Reload without alias-b.
        let reloaded_sources = sample_sources("prov-a", "http://example.com", "u1", "p1", 2, None, vec![alias_a]);
        let pruned = store.prune_for_sources(&reloaded_sources).expect("prune");
        assert_eq!(pruned, 1);
        assert!(store.get("prov-a", "prov-a").is_some());
        assert!(store.get("prov-a", "alias-a").is_some());
        assert!(store.get("prov-a", "alias-b").is_none());

        drop(store);
        let reopened = ProviderAccountInfoStore::open(&storage_dir).expect("reopen");
        assert_eq!(reopened.snapshot().len(), 2);
        assert!(reopened.get("prov-a", "alias-b").is_none());
    }

    #[test]
    fn mismatch_notification_deduplicates_across_reopen_and_clears_when_matching() {
        let dir = tempdir().expect("tempdir");
        let storage_dir = dir.path().to_string_lossy().to_string();
        let sources = sample_sources("prov-a", "http://example.com", "alice", "pass", 0, Some(1_000), vec![]);
        let identity = ProviderAccountIdentity::new("http://example.com", Some("alice"), Some("pass"));

        let commit = |store: &ProviderAccountInfoStore,
                      src: &ArcSwap<SourcesConfig>,
                      max: Option<u16>,
                      exp: Option<i64>,
                      active: Option<u32>,
                      origin: ProviderAccountInfoSource,
                      ts: i64| {
            store
                .commit_observation(
                    src,
                    None,
                    "prov-a",
                    identity,
                    commit_obs(Some(ProxyUserStatus::Active), exp, max, active, origin, ts),
                )
                .expect("commit")
        };

        let store = ProviderAccountInfoStore::open(&storage_dir).expect("open");
        // Configured max=0 (unlimited) vs provider max=3 (>= 1) is a mismatch.
        assert!(commit(&store, &sources, Some(3), Some(1_000), Some(1), ProviderAccountInfoSource::PlaylistLogin, 100)
            .mismatch_event
            .is_some());
        // Same values do not re-emit.
        assert!(commit(&store, &sources, Some(3), Some(1_000), Some(2), ProviderAccountInfoSource::PlaylistLogin, 200)
            .mismatch_event
            .is_none());
        drop(store);

        // Reopen and repeat: still does not re-emit.
        let reopened = ProviderAccountInfoStore::open(&storage_dir).expect("reopen");
        assert!(commit(&reopened, &sources, Some(3), Some(1_000), Some(0), ProviderAccountInfoSource::Panel, 300)
            .mismatch_event
            .is_none());
        // Changed provider value emits again.
        assert!(commit(&reopened, &sources, Some(4), Some(1_000), Some(0), ProviderAccountInfoSource::Panel, 400)
            .mismatch_event
            .is_some());

        // Matching values clear last_notified_mismatch (using matching configured_max=4).
        let matching = sample_sources("prov-a", "http://example.com", "alice", "pass", 4, Some(1_000), vec![]);
        assert!(commit(&reopened, &matching, Some(4), Some(1_000), Some(0), ProviderAccountInfoSource::Panel, 500)
            .mismatch_event
            .is_none());
        assert_eq!(reopened.get("prov-a", "prov-a").expect("rec").last_notified_mismatch, None);

        // Diverging exp_date alone does not emit a mismatch notification, while exp_date is still stored.
        assert!(commit(&reopened, &matching, Some(4), Some(2_000), Some(0), ProviderAccountInfoSource::Panel, 550)
            .mismatch_event
            .is_none());
        assert_eq!(reopened.get("prov-a", "prov-a").expect("rec").exp_date, Some(2_000));

        // Diverging max_connections again emits again.
        let again = commit(&reopened, &matching, Some(2), Some(2_000), Some(0), ProviderAccountInfoSource::Panel, 600);
        assert!(again.mismatch_event.is_some());
    }

    #[test]
    fn alias_check_attempt_and_error_persist_across_reopen_and_respect_identity() {
        let dir = tempdir().expect("tempdir");
        let storage_dir = dir.path().to_string_lossy().to_string();
        let alias = sample_alias("alias-a", "http://example.com", "u2", "p2", 2);
        let sources = sample_sources("prov-a", "http://example.com", "u1", "p1", 2, None, vec![alias]);
        let root_id = ProviderAccountIdentity::new("http://example.com", Some("u1"), Some("p1"));
        let alias_id = ProviderAccountIdentity::new("http://example.com", Some("u2"), Some("p2"));

        let store = ProviderAccountInfoStore::open(&storage_dir).expect("open");
        // Root accounts are never marked for alias check.
        assert!(!store.mark_alias_check_attempt(&sources, "prov-a", "prov-a", root_id, 100_000).expect("mark root"));

        assert!(store.mark_alias_check_attempt(&sources, "prov-a", "alias-a", alias_id, 100_000).expect("mark alias"));
        // Within 24 h cannot mark again.
        assert!(!store
            .mark_alias_check_attempt(&sources, "prov-a", "alias-a", alias_id, 100_000 + 86_399)
            .expect("within 24h"));
        assert!(store
            .record_alias_check_error(&sources, "prov-a", "alias-a", alias_id, "HTTP 401".to_string())
            .expect("record err"));
        drop(store);

        let reopened = ProviderAccountInfoStore::open(&storage_dir).expect("reopen");
        let rec = reopened.get("prov-a", "alias-a").expect("persisted");
        assert_eq!(rec.last_check_at, Some(100_000));
        assert_eq!(rec.last_check_error.as_deref(), Some("HTTP 401"));
        // Still skipped before 86400s after reopen, due at >= 86400s.
        assert!(!reopened
            .mark_alias_check_attempt(&sources, "prov-a", "alias-a", alias_id, 186_399)
            .expect("reopen skip"));
        assert!(reopened
            .mark_alias_check_attempt(&sources, "prov-a", "alias-a", alias_id, 186_400)
            .expect("reopen due"));

        // Successful AliasCheck observation clears last_check_error and keeps last_check_at.
        let outcome = reopened
            .commit_observation(
                &sources,
                Some("prov-a"),
                "alias-a",
                alias_id,
                commit_obs(
                    Some(ProxyUserStatus::Active),
                    None,
                    Some(2),
                    Some(0),
                    ProviderAccountInfoSource::AliasCheck,
                    186_401,
                ),
            )
            .expect("commit");
        assert!(outcome.committed);
        let rec = reopened.get("prov-a", "alias-a").expect("after success");
        assert_eq!(rec.last_check_at, Some(186_400));
        assert_eq!(rec.last_check_error, None);
    }

    fn single_account_sources(password: &str) -> ArcSwap<SourcesConfig> {
        sample_sources("prov-a", "http://example.com", "alice", password, 5, None, vec![])
    }

    fn login_observation() -> ProviderAccountObservationCommit {
        commit_obs(None, None, Some(2), None, ProviderAccountInfoSource::PlaylistLogin, 1_700_000_000)
    }

    #[test]
    fn commit_after_reload_and_prune_does_not_restore_a_retired_account() {
        let dir = tempdir().expect("tempdir");
        let store = ProviderAccountInfoStore::open(&dir.path().to_string_lossy()).expect("open store");
        let holder = single_account_sources("old-pass");
        let old_identity = ProviderAccountIdentity::new("http://example.com", Some("alice"), Some("old-pass"));

        holder.store(single_account_sources("new-pass").load_full());
        store.prune_for_sources(&holder).expect("prune");
        let outcome = store
            .commit_observation(&holder, Some("prov-a"), "prov-a", old_identity, login_observation())
            .expect("commit");

        assert!(!outcome.committed);
        assert_eq!(store.get("prov-a", "prov-a"), None);
    }

    #[test]
    fn commit_waiting_for_the_store_lock_sees_the_reloaded_sources() {
        let dir = tempdir().expect("tempdir");
        let store = ProviderAccountInfoStore::open(&dir.path().to_string_lossy()).expect("open store");
        let holder = single_account_sources("old-pass");
        let old_identity = ProviderAccountIdentity::new("http://example.com", Some("alice"), Some("old-pass"));

        std::thread::scope(|scope| {
            let stall = store.inner.lock();
            let commit = scope.spawn(|| {
                store.commit_observation(&holder, Some("prov-a"), "prov-a", old_identity, login_observation())
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            holder.store(single_account_sources("new-pass").load_full());
            drop(stall);
            assert!(!commit.join().expect("commit thread").expect("commit").committed);
        });

        assert_eq!(store.get("prov-a", "prov-a"), None);
    }

    #[test]
    fn successful_observation_of_any_source_clears_the_last_check_error() {
        let sources = sample_sources(
            "prov-a",
            "http://example.com",
            "root",
            "root-pass",
            5,
            None,
            vec![sample_alias("alias-1", "http://example.com", "u1", "p1", 1)],
        );
        let identity = ProviderAccountIdentity::new("http://example.com", Some("u1"), Some("p1"));

        for source in [
            ProviderAccountInfoSource::PlaylistLogin,
            ProviderAccountInfoSource::Panel,
            ProviderAccountInfoSource::AliasCheck,
        ] {
            let store = ProviderAccountInfoStore::in_memory();
            assert!(store.mark_alias_check_attempt(&sources, "prov-a", "alias-1", identity, 100).expect("mark"));
            assert!(store
                .record_alias_check_error(&sources, "prov-a", "alias-1", identity, "boom".to_string())
                .expect("record error"));

            store
                .commit_observation(
                    &sources,
                    Some("prov-a"),
                    "alias-1",
                    identity,
                    commit_obs(None, None, Some(1), None, source, 200),
                )
                .expect("commit");

            let record = store.get("prov-a", "alias-1").expect("record");
            assert_eq!(record.last_check_error, None, "{source:?}");
            assert_eq!(record.last_check_at, Some(100), "{source:?}");
        }
    }

    #[test]
    fn observation_without_any_value_leaves_the_record_untouched() {
        let dir = tempdir().expect("tempdir");
        let store = ProviderAccountInfoStore::open(&dir.path().to_string_lossy()).expect("open store");
        let sources = sample_sources(
            "prov-a",
            "http://example.com",
            "root",
            "root-pass",
            5,
            None,
            vec![sample_alias("alias-1", "http://example.com", "alice", "pass", 5)],
        );
        let identity = ProviderAccountIdentity::new("http://example.com", Some("alice"), Some("pass"));
        let empty = |at| commit_obs(None, None, None, None, ProviderAccountInfoSource::Panel, at);

        let outcome =
            store.commit_observation(&sources, Some("prov-a"), "alias-1", identity, empty(50)).expect("empty");
        assert!(!outcome.committed);
        assert_eq!(store.get("prov-a", "alias-1"), None);

        store
            .commit_observation(
                &sources,
                Some("prov-a"),
                "alias-1",
                identity,
                commit_obs(None, None, Some(3), Some(1), ProviderAccountInfoSource::PlaylistLogin, 100),
            )
            .expect("commit");
        assert!(store.mark_alias_check_attempt(&sources, "prov-a", "alias-1", identity, 100_000).expect("mark"));
        assert!(store
            .record_alias_check_error(&sources, "prov-a", "alias-1", identity, "401".to_string())
            .expect("record error"));
        let before = store.get("prov-a", "alias-1").expect("record");

        let outcome =
            store.commit_observation(&sources, Some("prov-a"), "alias-1", identity, empty(900)).expect("empty");

        assert!(!outcome.committed);
        assert_eq!(store.get("prov-a", "alias-1"), Some(before));
    }

    #[test]
    fn active_connections_are_replaced_not_merged() {
        let store = ProviderAccountInfoStore::in_memory();
        let sources = single_account_sources("pass");
        let identity = ProviderAccountIdentity::new("http://example.com", Some("alice"), Some("pass"));
        let commit = |observation| {
            store.commit_observation(&sources, Some("prov-a"), "prov-a", identity, observation).expect("commit");
            store.get("prov-a", "prov-a").expect("record")
        };

        let first = commit(commit_obs(None, None, Some(2), Some(2), ProviderAccountInfoSource::PlaylistLogin, 100));
        assert_eq!(first.active_connections, Some(2));

        let second = commit(commit_obs(None, Some(2_000), None, None, ProviderAccountInfoSource::Panel, 200));
        assert_eq!(second.active_connections, None);
        assert_eq!(second.max_connections, Some(2));
    }

    #[test]
    fn check_times_follow_accounts_that_swap_their_names() {
        let dir = tempdir().expect("tempdir");
        let storage_dir = dir.path().to_string_lossy().to_string();
        let store = ProviderAccountInfoStore::open(&storage_dir).expect("open store");
        let sources = |first: &str, second: &str| {
            sample_sources(
                "prov-a",
                "http://example.com",
                "root",
                "root-pass",
                5,
                None,
                vec![
                    sample_alias("alias-1", "http://example.com", first, "pass", 5),
                    sample_alias("alias-2", "http://example.com", second, "pass", 5),
                ],
            )
        };
        let before = sources("alice", "bob");
        for (account, user, checked_at) in [("alias-1", "alice", 100_000), ("alias-2", "bob", 200_000)] {
            let identity = ProviderAccountIdentity::new("http://example.com", Some(user), Some("pass"));
            assert!(store.mark_alias_check_attempt(&before, "prov-a", account, identity, checked_at).expect("mark"));
        }

        assert_eq!(store.prune_for_sources(&sources("bob", "alice")).expect("prune"), 2);

        let reopened = ProviderAccountInfoStore::open(&storage_dir).expect("reopen store");
        let checked_at = |account| reopened.get("prov-a", account).and_then(|record| record.last_check_at);
        assert_eq!(checked_at("alias-1"), Some(200_000));
        assert_eq!(checked_at("alias-2"), Some(100_000));
    }
}
