//! Parse-once EPG source store.
//!
//! Every EPG source (a shared `epg_sources` entry, or an input-scoped `auto`/inline/plugin source) is parsed
//! once per download into a directory holding:
//!
//! - `headers.db`: `BPlusTree<folded channel id, PersistedEpgChannelMeta>`, the small per-channel index the
//!   matcher scans (display names, `<lcn>`, icon, programme span and count),
//! - `channels.db`: `BPlusTree<folded channel id, EpgChannel>` with the programmes inside the retention window,
//!   sorted by start and deduplicated,
//! - `meta.json`: fetch bookkeeping, totals, health and the last quality-gate rejection,
//! - `source.xml` / `source.ics`: the raw document the store was built from, kept for the plugin-hook path
//!   that has to see the source as a tag stream.
//!
//! A new ingest is built into staging files and only published once it passes the quality gate, so a broken
//! upstream response never replaces the last known good store.
//!
//! Building `channels.db` never holds a whole guide in memory: programmes are spilled into a temporary
//! `BPlusTree` keyed by `(folded id, start, seq)` and read back in key order, one channel at a time.

use serde::{Deserialize, Serialize};
use shared::{
    model::{EpgChannel, EpgProgramme, EpgQualityRejection, EpgStoreStatus},
    utils::{arc_str_option_serde, arc_str_serde, arc_str_vec_serde, Internable},
};
use std::{
    collections::{BTreeMap, HashMap},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_btree::{
    get_file_path_for_db_index, publish_staged_database, sidecar_lock_path, wal_path, wal_temporary_path, BPlusTree,
    BPlusTreeQuery, BPlusTreeUpdate, FlushPolicy,
};
use tuliprox_core::{
    model::ConfigEpgQuality,
    utils::{fold_epg_id_arc, with_folded_epg_id},
};

/// Directory below `storage_dir` holding the stores of shared `epg_sources`.
pub const EPG_SOURCES_DIR: &str = "epg_sources";
pub const EPG_STORE_HEADERS_DB: &str = "headers.db";
pub const EPG_STORE_CHANNELS_DB: &str = "channels.db";
pub const EPG_STORE_META: &str = "meta.json";
/// Lock path (via `FileLockManager`) serialising writers of one store; readers take its read lock.
pub const EPG_STORE_LOCK: &str = ".store.lock";
const EPG_STORE_HEADERS_STAGING: &str = "headers.staging.db";
const EPG_STORE_CHANNELS_STAGING: &str = "channels.staging.db";
const EPG_STORE_SPILL_PREFIX: &str = ".spill-";

/// Channels written to `channels.db` per upsert batch.
const EPG_STORE_BATCH_SIZE: usize = 256;
/// Programmes buffered before they are flushed into the spill tree.
const EPG_SPILL_BATCH_SIZE: usize = 4096;
/// Upsert batches between commits, so a writer's pending pages stay bounded.
const EPG_BATCHES_PER_COMMIT: usize = 16;

pub const EPG_STORE_META_VERSION: u32 = 1;

/// One channel of a parsed source as the matcher sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedEpgChannelMeta {
    /// The channel id in the source's original case.
    #[serde(with = "arc_str_serde")]
    pub id: Arc<str>,
    #[serde(with = "arc_str_vec_serde")]
    pub display_names: Vec<Arc<str>>,
    /// XMLTV `<lcn>`, kept so channel-number matching still works.
    #[serde(default, with = "arc_str_option_serde")]
    pub lcn: Option<Arc<str>>,
    #[serde(default, with = "arc_str_option_serde")]
    pub icon: Option<Arc<str>>,
    /// Span of the stored (retained) programmes; `0` when there are none.
    pub min_start: i64,
    pub max_stop: i64,
    pub programme_count: u32,
}

impl PersistedEpgChannelMeta {
    pub fn new(id: Arc<str>) -> Self {
        Self { id, display_names: Vec::new(), lcn: None, icon: None, min_start: 0, max_stop: 0, programme_count: 0 }
    }

    pub fn title(&self) -> Option<Arc<str>> { self.display_names.first().cloned() }
}

/// `meta.json` of a store.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PersistedEpgStoreMeta {
    #[serde(default)]
    pub version: u32,
    /// Configured shared source name, or a label for input-scoped stores.
    #[serde(default)]
    pub source_name: String,
    #[serde(default)]
    pub url_redacted: String,
    /// Attributes of the `<tv>` root element.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tv_attributes: Option<BTreeMap<String, String>>,
    /// Hash over the channel headers; changes when channels are added, removed or renamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub headers_hash: Option<String>,
    #[serde(default)]
    pub retention_past_secs: u64,
    #[serde(default)]
    pub retention_future_secs: u64,
    #[serde(default)]
    pub channel_count: u32,
    /// Channels with at least one programme ending after the build time.
    #[serde(default)]
    pub active_channel_count: u32,
    #[serde(default)]
    pub programme_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_start: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_stop: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub etag: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// SHA-256 of the raw document the published store was built from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_sha256: Option<String>,
    /// Last fetch attempt of any outcome; drives the retry cooldown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_successful_update_at: Option<i64>,
    /// When `headers.db`/`channels.db` were last built (the retention window is relative to it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub built_at: Option<i64>,
    #[serde(default)]
    pub status: EpgStoreStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_rejection: Option<EpgQualityRejection>,
}

impl PersistedEpgStoreMeta {
    /// Whether a published store exists behind this meta.
    pub fn has_published_store(&self) -> bool { self.last_successful_update_at.is_some() }

    /// A fresh fetch is due: the TTL since the last success has passed, a failed attempt's cooldown has passed,
    /// or the configured retention window differs from the one the store was built with.
    pub fn is_refresh_due(&self, now: i64, cache_duration_secs: u64, past_secs: u64, future_secs: u64) -> bool {
        if self.retention_past_secs != past_secs || self.retention_future_secs != future_secs {
            return self.cooldown_elapsed(now, 0);
        }
        let ttl = i64::try_from(cache_duration_secs).unwrap_or(i64::MAX);
        match self.last_successful_update_at {
            Some(success) if now.saturating_sub(success) < ttl => false,
            _ => self.cooldown_elapsed(now, cache_duration_secs),
        }
    }

    /// The minimum spacing between attempts after a failure or rejection, so restarts and cron runs do not
    /// hammer (and risk a ban from) an upstream that keeps failing.
    pub fn cooldown_elapsed(&self, now: i64, cache_duration_secs: u64) -> bool {
        let failed_last = self.last_attempt_at.is_some()
            && self.last_attempt_at != self.last_successful_update_at
            && !matches!(self.status, EpgStoreStatus::Ok);
        if !failed_last {
            return true;
        }
        let cooldown = i64::try_from(epg_failure_cooldown_secs(cache_duration_secs)).unwrap_or(i64::MAX);
        self.last_attempt_at.is_none_or(|attempt| now.saturating_sub(attempt) >= cooldown)
    }
}

/// Retry spacing after a failed or rejected fetch: the cache TTL, clamped to 5 minutes .. 6 hours.
pub fn epg_failure_cooldown_secs(cache_duration_secs: u64) -> u64 { cache_duration_secs.clamp(300, 6 * 3600) }

/// Totals of a candidate (or published) store, used by the quality gate.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct EpgStoreStats {
    pub channel_count: u32,
    pub active_channel_count: u32,
    pub programme_count: u64,
    pub min_start: Option<i64>,
    pub max_stop: Option<i64>,
}

/// The files of one store directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EpgStorePaths {
    pub dir: PathBuf,
}

impl EpgStorePaths {
    pub fn new(dir: impl Into<PathBuf>) -> Self { Self { dir: dir.into() } }

    /// The store of a shared source: `{storage_dir}/epg_sources/{store_dir_name}`.
    pub fn shared(storage_dir: &Path, store_dir_name: &str) -> Self {
        Self::new(storage_dir.join(EPG_SOURCES_DIR).join(store_dir_name))
    }

    /// An input-scoped store: `{input_storage_dir}/epg_{short_hash(identity)}`.
    pub fn input_scoped(input_storage_dir: &Path, identity: &str) -> Self {
        Self::new(input_storage_dir.join(format!("epg_{}", shared::utils::short_hash(identity).to_ascii_lowercase())))
    }

    pub fn headers_db(&self) -> PathBuf { self.dir.join(EPG_STORE_HEADERS_DB) }
    pub fn channels_db(&self) -> PathBuf { self.dir.join(EPG_STORE_CHANNELS_DB) }
    pub fn meta_json(&self) -> PathBuf { self.dir.join(EPG_STORE_META) }
    pub fn lock_path(&self) -> PathBuf { self.dir.join(EPG_STORE_LOCK) }
    pub fn raw_file(&self, extension: &str) -> PathBuf { self.dir.join(format!("source.{extension}")) }
    fn headers_staging(&self) -> PathBuf { self.dir.join(EPG_STORE_HEADERS_STAGING) }
    fn channels_staging(&self) -> PathBuf { self.dir.join(EPG_STORE_CHANNELS_STAGING) }

    /// Whether both trees of a published store exist.
    pub fn is_published(&self) -> bool { self.headers_db().is_file() && self.channels_db().is_file() }
}

/// Reads `meta.json`; a missing or unreadable file reads as the default (no store yet).
pub fn read_epg_store_meta(paths: &EpgStorePaths) -> PersistedEpgStoreMeta {
    match std::fs::read(paths.meta_json()) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|err| {
            log::warn!("Ignoring unreadable EPG store meta {}: {err}", paths.meta_json().display());
            PersistedEpgStoreMeta::default()
        }),
        Err(_) => PersistedEpgStoreMeta::default(),
    }
}

/// Atomically replaces `meta.json` (temp file + persist, portable across platforms).
pub fn write_epg_store_meta(paths: &EpgStorePaths, meta: &PersistedEpgStoreMeta) -> io::Result<()> {
    std::fs::create_dir_all(&paths.dir)?;
    let mut meta = meta.clone();
    meta.version = EPG_STORE_META_VERSION;
    let bytes = serde_json::to_vec_pretty(&meta).map_err(io::Error::other)?;
    let mut temp = tempfile::Builder::new().prefix(".meta-").suffix(".tmp").tempfile_in(&paths.dir)?;
    io::Write::write_all(&mut temp, &bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(paths.meta_json()).map_err(|err| err.error)?;
    Ok(())
}

/// Removes a B+Tree file and every companion file the engine derives from its path.
pub fn remove_epg_tree_files(path: &Path) {
    for file in [
        path.to_path_buf(),
        get_file_path_for_db_index(path),
        wal_path(path),
        wal_temporary_path(path),
        sidecar_lock_path(path),
    ] {
        match std::fs::remove_file(&file) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => log::warn!("Failed to remove EPG store file {}: {err}", file.display()),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
struct EpgSpillKey {
    #[serde(with = "arc_str_serde")]
    folded_id: Arc<str>,
    start: i64,
    seq: u64,
}

/// The temporary spill tree; its files are removed on drop, including on error and panic.
struct SpillTree {
    path: PathBuf,
    updater: Option<BPlusTreeUpdate<EpgSpillKey, EpgProgramme>>,
}

impl Drop for SpillTree {
    fn drop(&mut self) {
        self.updater.take();
        remove_epg_tree_files(&self.path);
    }
}

/// Builds a candidate store with bounded memory.
pub struct EpgStoreBuilder {
    paths: EpgStorePaths,
    built_at: i64,
    window_start: i64,
    window_end: i64,
    past_secs: u64,
    future_secs: u64,
    headers: HashMap<Arc<str>, PersistedEpgChannelMeta>,
    tv_attributes: Option<BTreeMap<String, String>>,
    spill: SpillTree,
    batch: Vec<(EpgSpillKey, EpgProgramme)>,
    batches_since_commit: usize,
    seq: u64,
    dropped_outside_window: u64,
}

impl EpgStoreBuilder {
    /// Starts a build in `paths.dir`; programmes outside `[now - past, now + future]` are dropped.
    pub fn new(paths: EpgStorePaths, now: i64, past_secs: u64, future_secs: u64) -> io::Result<Self> {
        std::fs::create_dir_all(&paths.dir)?;
        let spill_path = paths.dir.join(format!("{EPG_STORE_SPILL_PREFIX}{}.db", uuid::Uuid::new_v4().simple()));
        BPlusTree::<EpgSpillKey, EpgProgramme>::new()
            .store(&spill_path)
            .map_err(|err| io::Error::other(format!("create EPG spill tree: {err}")))?;
        let mut spill = SpillTree { path: spill_path, updater: None };
        let mut updater = BPlusTreeUpdate::<EpgSpillKey, EpgProgramme>::try_new(&spill.path)?;
        updater.set_flush_policy(FlushPolicy::Batch);
        spill.updater = Some(updater);
        Ok(Self {
            paths,
            built_at: now,
            window_start: now.saturating_sub(i64::try_from(past_secs).unwrap_or(i64::MAX)),
            window_end: now.saturating_add(i64::try_from(future_secs).unwrap_or(i64::MAX)),
            past_secs,
            future_secs,
            headers: HashMap::new(),
            tv_attributes: None,
            spill,
            batch: Vec::with_capacity(EPG_SPILL_BATCH_SIZE),
            batches_since_commit: 0,
            seq: 0,
            dropped_outside_window: 0,
        })
    }

    pub fn set_tv_attributes(&mut self, attributes: BTreeMap<String, String>) {
        if !attributes.is_empty() && self.tv_attributes.is_none() {
            self.tv_attributes = Some(attributes);
        }
    }

    /// Registers a `<channel>`. A repeated id merges its display names into the first occurrence.
    pub fn add_channel(&mut self, channel: PersistedEpgChannelMeta) {
        let folded = fold_epg_id_arc(&channel.id);
        match self.headers.get_mut(&folded) {
            Some(existing) => {
                for name in channel.display_names {
                    if !existing.display_names.contains(&name) {
                        existing.display_names.push(name);
                    }
                }
                if existing.lcn.is_none() {
                    existing.lcn = channel.lcn;
                }
                if existing.icon.is_none() {
                    existing.icon = channel.icon;
                }
            }
            None => {
                self.headers.insert(
                    folded,
                    PersistedEpgChannelMeta { min_start: 0, max_stop: 0, programme_count: 0, ..channel },
                );
            }
        }
    }

    /// Adds a programme of `channel_id`. Programmes outside the retention window are dropped here, before they
    /// cost any disk or memory.
    pub fn add_programme(&mut self, channel_id: &Arc<str>, programme: EpgProgramme) -> io::Result<()> {
        if programme.stop < self.window_start || programme.start > self.window_end || programme.stop < programme.start {
            self.dropped_outside_window += 1;
            return Ok(());
        }
        let folded = fold_epg_id_arc(channel_id);
        if !self.headers.contains_key(&folded) {
            // XMLTV allows programmes of channels without a `<channel>` element; index them by their own id.
            self.headers.insert(Arc::clone(&folded), PersistedEpgChannelMeta::new(Arc::clone(channel_id)));
        }
        self.seq += 1;
        self.batch.push((EpgSpillKey { folded_id: folded, start: programme.start, seq: self.seq }, programme));
        if self.batch.len() >= EPG_SPILL_BATCH_SIZE {
            self.flush_spill()?;
        }
        Ok(())
    }

    fn flush_spill(&mut self) -> io::Result<()> {
        if self.batch.is_empty() {
            return Ok(());
        }
        let updater = self.spill.updater.as_mut().ok_or_else(|| io::Error::other("EPG spill tree is closed"))?;
        let items: Vec<(&EpgSpillKey, &EpgProgramme)> = self.batch.iter().map(|(key, value)| (key, value)).collect();
        let prepared = BPlusTreeUpdate::<EpgSpillKey, EpgProgramme>::prepare_upsert_batch(&items)?;
        updater.upsert_batch_encoded(prepared)?;
        self.batch.clear();
        self.batches_since_commit += 1;
        if self.batches_since_commit >= EPG_BATCHES_PER_COMMIT {
            updater.commit()?;
            self.batches_since_commit = 0;
        }
        Ok(())
    }

    /// Writes the staging trees and returns the candidate with its totals. Nothing is published yet.
    pub fn finish(mut self) -> io::Result<EpgStoreCandidate> {
        self.flush_spill()?;
        if let Some(mut updater) = self.spill.updater.take() {
            updater.commit()?;
        }

        let channels_staging = self.paths.channels_staging();
        let headers_staging = self.paths.headers_staging();
        remove_epg_tree_files(&channels_staging);
        remove_epg_tree_files(&headers_staging);
        let staging_guard = StagingGuard { paths: vec![channels_staging.clone(), headers_staging.clone()] };

        BPlusTree::<Arc<str>, EpgChannel>::new()
            .store(&channels_staging)
            .map_err(|err| io::Error::other(format!("create EPG channel tree: {err}")))?;
        let mut channels = BPlusTreeUpdate::<Arc<str>, EpgChannel>::try_new(&channels_staging)?;
        channels.set_flush_policy(FlushPolicy::Batch);

        let mut stats = EpgStoreStats::default();
        let mut pending: Vec<(Arc<str>, EpgChannel)> = Vec::with_capacity(EPG_STORE_BATCH_SIZE);
        let mut batches_since_commit = 0usize;
        let mut current: Option<(Arc<str>, Vec<EpgProgramme>)> = None;

        let built_at = self.built_at;
        {
            let mut spill = BPlusTreeQuery::<EpgSpillKey, EpgProgramme>::try_new(&self.spill.path)?;
            for entry in spill.iter() {
                let (key, programme) = entry.map_err(io::Error::other)?;
                match current.as_mut() {
                    Some((folded, programmes)) if *folded == key.folded_id => programmes.push(programme),
                    _ => {
                        if let Some((folded, programmes)) = current.take() {
                            flush_channel(built_at, folded, programmes, &mut self.headers, &mut pending, &mut stats);
                            if pending.len() >= EPG_STORE_BATCH_SIZE {
                                upsert_channels(&mut channels, &mut pending, &mut batches_since_commit)?;
                            }
                        }
                        current = Some((key.folded_id, vec![programme]));
                    }
                }
            }
        }
        if let Some((folded, programmes)) = current.take() {
            flush_channel(built_at, folded, programmes, &mut self.headers, &mut pending, &mut stats);
        }
        upsert_channels(&mut channels, &mut pending, &mut batches_since_commit)?;
        channels.commit()?;
        drop(channels);

        stats.channel_count = u32::try_from(self.headers.len()).unwrap_or(u32::MAX);
        let headers_hash = headers_hash(&self.headers);
        let mut header_tree = BPlusTree::<Arc<str>, PersistedEpgChannelMeta>::new();
        for (folded, header) in self.headers.drain() {
            header_tree.insert(folded, header);
        }
        header_tree.store(&headers_staging).map_err(|err| io::Error::other(format!("store EPG header tree: {err}")))?;

        let candidate = EpgStoreCandidate {
            paths: self.paths.clone(),
            stats,
            tv_attributes: self.tv_attributes.take(),
            headers_hash,
            built_at: self.built_at,
            past_secs: self.past_secs,
            future_secs: self.future_secs,
            staging: Some(staging_guard),
        };
        log::debug!(
            "Built EPG store candidate in {}: {} channels, {} programmes ({} outside the retention window)",
            candidate.paths.dir.display(),
            stats.channel_count,
            stats.programme_count,
            self.dropped_outside_window
        );
        Ok(candidate)
    }
}

/// Finalises one channel read back from the spill tree and queues it for `channels.db`.
fn flush_channel(
    built_at: i64,
    folded: Arc<str>,
    programmes: Vec<EpgProgramme>,
    headers: &mut HashMap<Arc<str>, PersistedEpgChannelMeta>,
    pending: &mut Vec<(Arc<str>, EpgChannel)>,
    stats: &mut EpgStoreStats,
) {
    let programmes = dedup_sorted_programmes(programmes);
    let Some(header) = headers.get_mut(&folded) else { return };
    header.programme_count = u32::try_from(programmes.len()).unwrap_or(u32::MAX);
    header.min_start = programmes.first().map_or(0, |programme| programme.start);
    header.max_stop = programmes.iter().map(|programme| programme.stop).max().unwrap_or(0);
    stats.programme_count = stats.programme_count.saturating_add(u64::try_from(programmes.len()).unwrap_or(u64::MAX));
    if header.max_stop > built_at {
        stats.active_channel_count += 1;
    }
    if !programmes.is_empty() {
        stats.min_start = Some(stats.min_start.map_or(header.min_start, |min| min.min(header.min_start)));
        stats.max_stop = Some(stats.max_stop.map_or(header.max_stop, |max| max.max(header.max_stop)));
    }
    pending.push((
        folded,
        EpgChannel { id: Arc::clone(&header.id), title: header.title(), icon: header.icon.clone(), programmes },
    ));
}

fn upsert_channels(
    channels: &mut BPlusTreeUpdate<Arc<str>, EpgChannel>,
    pending: &mut Vec<(Arc<str>, EpgChannel)>,
    batches_since_commit: &mut usize,
) -> io::Result<()> {
    if pending.is_empty() {
        return Ok(());
    }
    let items: Vec<(&Arc<str>, &EpgChannel)> = pending.iter().map(|(key, value)| (key, value)).collect();
    let prepared = BPlusTreeUpdate::<Arc<str>, EpgChannel>::prepare_upsert_batch(&items)?;
    channels.upsert_batch_encoded(prepared)?;
    pending.clear();
    *batches_since_commit += 1;
    if *batches_since_commit >= EPG_BATCHES_PER_COMMIT {
        channels.commit()?;
        *batches_since_commit = 0;
    }
    Ok(())
}

/// Programmes arrive sorted by `(start, arrival)`; a repeat of the same `start`/`stop` keeps the first.
fn dedup_sorted_programmes(mut programmes: Vec<EpgProgramme>) -> Vec<EpgProgramme> {
    programmes.dedup_by(|later, earlier| later.start == earlier.start && later.stop == earlier.stop);
    programmes
}

fn headers_hash(headers: &HashMap<Arc<str>, PersistedEpgChannelMeta>) -> String {
    let mut keys: Vec<&Arc<str>> = headers.keys().collect();
    keys.sort_unstable();
    let mut hasher = blake3::Hasher::new();
    for key in keys {
        let Some(header) = headers.get(key) else { continue };
        hasher.update(header.id.as_bytes());
        hasher.update(&[0]);
        for name in &header.display_names {
            hasher.update(name.as_bytes());
            hasher.update(&[1]);
        }
        if let Some(lcn) = header.lcn.as_deref() {
            hasher.update(lcn.as_bytes());
        }
        hasher.update(&[2]);
        if let Some(icon) = header.icon.as_deref() {
            hasher.update(icon.as_bytes());
        }
        hasher.update(&[3]);
    }
    hasher.finalize().to_hex()[..16].to_string()
}

struct StagingGuard {
    paths: Vec<PathBuf>,
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        for path in &self.paths {
            remove_epg_tree_files(path);
        }
    }
}

/// A built but unpublished store. Dropping it discards the staging files.
pub struct EpgStoreCandidate {
    paths: EpgStorePaths,
    pub stats: EpgStoreStats,
    pub tv_attributes: Option<BTreeMap<String, String>>,
    pub headers_hash: String,
    pub built_at: i64,
    pub past_secs: u64,
    pub future_secs: u64,
    staging: Option<StagingGuard>,
}

impl EpgStoreCandidate {
    /// Publishes the staging trees over the live ones and records the new totals in `meta`.
    ///
    /// The caller holds the store's write lock and writes `meta` afterwards.
    pub fn publish(mut self, meta: &mut PersistedEpgStoreMeta) -> io::Result<()> {
        publish_staged_database::<Arc<str>, EpgChannel>(&self.paths.channels_staging(), &self.paths.channels_db())?;
        publish_staged_database::<Arc<str>, PersistedEpgChannelMeta>(
            &self.paths.headers_staging(),
            &self.paths.headers_db(),
        )?;
        self.staging.take();
        meta.tv_attributes = self.tv_attributes.take();
        meta.headers_hash = Some(std::mem::take(&mut self.headers_hash));
        meta.retention_past_secs = self.past_secs;
        meta.retention_future_secs = self.future_secs;
        meta.channel_count = self.stats.channel_count;
        meta.active_channel_count = self.stats.active_channel_count;
        meta.programme_count = self.stats.programme_count;
        meta.min_start = self.stats.min_start;
        meta.max_stop = self.stats.max_stop;
        meta.built_at = Some(self.built_at);
        Ok(())
    }

    /// Drops the staging trees, leaving the last known good store untouched.
    pub fn discard(self) {}
}

/// Checks a candidate against the configured quality thresholds and the previous good store.
///
/// The percentage checks only apply when there is a previous store with a non-zero total, and use `u128`
/// cross-multiplication so large counts cannot overflow.
///
/// `candidate_retention` is the `(past, future)` window the candidate was built with. When it differs from the
/// previous store's window the totals are not comparable, so the percentage checks are skipped.
pub fn evaluate_epg_quality_gate(
    quality: &ConfigEpgQuality,
    candidate: &EpgStoreStats,
    candidate_retention: (u64, u64),
    previous: &PersistedEpgStoreMeta,
    now: i64,
) -> Result<(), EpgQualityRejection> {
    if !quality.enabled {
        return Ok(());
    }
    let reject = |reason: String| EpgQualityRejection {
        at: now,
        reason,
        candidate_channel_count: candidate.channel_count,
        candidate_active_channel_count: candidate.active_channel_count,
        candidate_programme_count: candidate.programme_count,
        previous_channel_count: previous.channel_count,
        previous_programme_count: previous.programme_count,
    };
    if quality.min_channels > 0 && candidate.channel_count < quality.min_channels {
        return Err(reject(format!(
            "{} channels is below the minimum of {}",
            candidate.channel_count, quality.min_channels
        )));
    }
    if quality.require_future_programmes && candidate.active_channel_count == 0 {
        return Err(reject("no channel has programmes ending in the future".to_string()));
    }
    let same_window = candidate_retention == (previous.retention_past_secs, previous.retention_future_secs);
    if previous.has_published_store() && same_window {
        if previous.channel_count > 0
            && u128::from(candidate.channel_count) * 100
                < u128::from(previous.channel_count) * u128::from(quality.min_channels_percent)
        {
            return Err(reject(format!(
                "{} channels is below {}% of the previous {}",
                candidate.channel_count, quality.min_channels_percent, previous.channel_count
            )));
        }
        if previous.programme_count > 0
            && u128::from(candidate.programme_count) * 100
                < u128::from(previous.programme_count) * u128::from(quality.min_programmes_percent)
        {
            return Err(reject(format!(
                "{} programmes is below {}% of the previous {}",
                candidate.programme_count, quality.min_programmes_percent, previous.programme_count
            )));
        }
    }
    Ok(())
}

/// Read access to a published store. Callers hold the store's read lock while they use it.
pub struct EpgStoreReader {
    paths: EpgStorePaths,
}

impl EpgStoreReader {
    /// `None` when no store has been published in `paths.dir` yet.
    pub fn open(paths: EpgStorePaths) -> Option<Self> { paths.is_published().then_some(Self { paths }) }

    pub fn paths(&self) -> &EpgStorePaths { &self.paths }

    pub fn meta(&self) -> PersistedEpgStoreMeta { read_epg_store_meta(&self.paths) }

    /// Every channel header, in folded-id order.
    pub fn headers(&self) -> io::Result<Vec<PersistedEpgChannelMeta>> {
        let mut tree = BPlusTreeQuery::<Arc<str>, PersistedEpgChannelMeta>::try_new(&self.paths.headers_db())?;
        tree.iter().map(|entry| entry.map(|(_, header)| header).map_err(io::Error::other)).collect()
    }

    /// Calls `f` for each header without collecting them.
    pub fn for_each_header(&self, mut f: impl FnMut(PersistedEpgChannelMeta)) -> io::Result<()> {
        let mut tree = BPlusTreeQuery::<Arc<str>, PersistedEpgChannelMeta>::try_new(&self.paths.headers_db())?;
        for entry in tree.iter() {
            let (_, header) = entry.map_err(io::Error::other)?;
            f(header);
        }
        Ok(())
    }

    pub fn header(&self, channel_id: &str) -> io::Result<Option<PersistedEpgChannelMeta>> {
        let mut tree = BPlusTreeQuery::<Arc<str>, PersistedEpgChannelMeta>::try_new(&self.paths.headers_db())?;
        let key = with_folded_epg_id(channel_id, |folded| folded.intern());
        tree.query(&key).map_err(io::Error::other)
    }

    /// Point-reads the channels `channel_ids` (any case), shifting programme times by `time_shift_minutes`.
    ///
    /// Each returned programme carries its channel id, as the guide parser's output does.
    pub fn channels(&self, channel_ids: &[Arc<str>], time_shift_minutes: i32) -> io::Result<Vec<EpgChannel>> {
        let mut tree = BPlusTreeQuery::<Arc<str>, EpgChannel>::try_new(&self.paths.channels_db())?;
        let mut result = Vec::with_capacity(channel_ids.len());
        for id in channel_ids {
            let key = fold_epg_id_arc(id);
            if let Some(channel) = tree.query(&key).map_err(io::Error::other)? {
                result.push(prepare_read_channel(channel, time_shift_minutes));
            }
        }
        Ok(result)
    }

    /// Every channel with its programmes, in folded-id order. Meant for small consumers (UI previews).
    pub fn for_each_channel(&self, time_shift_minutes: i32, mut f: impl FnMut(EpgChannel)) -> io::Result<()> {
        let mut tree = BPlusTreeQuery::<Arc<str>, EpgChannel>::try_new(&self.paths.channels_db())?;
        for entry in tree.iter() {
            let (_, channel) = entry.map_err(io::Error::other)?;
            f(prepare_read_channel(channel, time_shift_minutes));
        }
        Ok(())
    }
}

fn prepare_read_channel(mut channel: EpgChannel, time_shift_minutes: i32) -> EpgChannel {
    let shift = i64::from(time_shift_minutes) * 60;
    let id = Arc::clone(&channel.id);
    for programme in &mut channel.programmes {
        programme.start = programme.start.saturating_add(shift);
        programme.stop = programme.stop.saturating_add(shift);
        programme.set_transient_channel_id(Arc::clone(&id));
    }
    channel
}

/// Removes store directories under `{storage_dir}/epg_sources/` that no configured shared source owns.
pub fn cleanup_orphan_epg_stores(storage_dir: &Path, keep_dir_names: &[&str]) -> io::Result<usize> {
    let root = storage_dir.join(EPG_SOURCES_DIR);
    let entries = match std::fs::read_dir(&root) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if keep_dir_names.contains(&name) {
            continue;
        }
        match std::fs::remove_dir_all(entry.path()) {
            Ok(()) => {
                removed += 1;
                log::info!("Removed EPG store of a source that is no longer configured: {name}");
            }
            Err(err) => log::warn!("Failed to remove orphan EPG store {}: {err}", entry.path().display()),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests;
