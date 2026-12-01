use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fmt::Write as _,
    io,
    path::{Path, PathBuf},
};
use tuliprox_core::utils::{
    atomic_json_store::{
        write_file_atomic_with_ops, write_json_atomic_with_ops, AtomicWriteError, AtomicWriteOps, AtomicWriteStage,
        RealAtomicWriteOps,
    },
    constant_time_eq, FileLockManager,
};

pub const SYNC_ID_MIN_LEN: usize = 22;
pub const SYNC_ID_MAX_LEN: usize = 64;
pub const TOKEN_MIN_LEN: usize = 32;
pub const TOKEN_MAX_LEN: usize = 128;
pub const DEVICE_ID_MIN_LEN: usize = 16;
pub const DEVICE_ID_MAX_LEN: usize = 64;
pub const DEVICE_LABEL_MIN_LEN: usize = 40;
pub const DEVICE_LABEL_MAX_LEN: usize = 600;
pub const DEVICE_SLOT_HEX_LEN: usize = 32;
pub const MIN_BLOB_BYTES: usize = 29;
pub const MAX_BLOB_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_TOTAL_BLOB_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const SYNC_RETENTION_SECS: i64 = 90 * 24 * 60 * 60;
pub const SYNC_REVOKED_RETENTION_SECS: i64 = 30 * 24 * 60 * 60;
pub const SYNC_TOUCH_SECS: i64 = 24 * 60 * 60;
pub const SYNC_DEVICE_TOUCH_SECS: i64 = 60 * 60;
pub const DEVICE_IDLE_SECS: i64 = 30 * 24 * 60 * 60;
pub const REMOVED_DEVICE_BLOCK_SECS: i64 = 30 * 24 * 60 * 60;
pub const MAX_DEVICES: u32 = 0;

const META_FILE_NAME: &str = "meta.json";
const VERSION_MAX_DIGITS: usize = 12;
const BUDGET_LOCK_KEY: &str = "vesper-sync-budget";

/// Time source for Vesper sync repository operations.
///
/// Operations sample [`VesperSyncClock::now`] inside the per-sync lock before loading `meta.json`
/// and evaluating expiry so checks and recorded timestamps reflect lock acquisition time.
#[derive(Clone)]
pub enum VesperSyncClock {
    /// Current wall-clock time in unix seconds.
    System,
    /// Fixed timestamp in unix seconds for deterministic tests.
    Fixed(i64),
    /// Dynamic callback returning unix seconds.
    Custom(std::sync::Arc<dyn Fn() -> i64 + Send + Sync>),
}

impl std::fmt::Debug for VesperSyncClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::System => f.write_str("VesperSyncClock::System"),
            Self::Fixed(now) => f.debug_tuple("VesperSyncClock::Fixed").field(now).finish(),
            Self::Custom(_) => f.write_str("VesperSyncClock::Custom(..)"),
        }
    }
}

impl VesperSyncClock {
    /// Returns the production system wall clock.
    #[must_use]
    pub const fn system() -> Self { Self::System }

    /// Returns a fixed-timestamp clock for tests.
    #[must_use]
    pub const fn fixed(now: i64) -> Self { Self::Fixed(now) }

    /// Returns a clock backed by a custom callback.
    #[must_use]
    pub fn custom(f: impl Fn() -> i64 + Send + Sync + 'static) -> Self { Self::Custom(std::sync::Arc::new(f)) }

    /// Samples the current unix timestamp in seconds.
    #[must_use]
    pub fn now(&self) -> i64 {
        match self {
            Self::System => chrono::Utc::now().timestamp(),
            Self::Fixed(now) => *now,
            Self::Custom(f) => f(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum VesperSyncError {
    #[error("invalid {0}")]
    InvalidInput(&'static str),
    #[error("blob exceeds maximum size")]
    PayloadTooLarge,
    #[error("wrong vault token")]
    WrongToken,
    #[error("device removed")]
    DeviceRemoved,
    #[error("device limit reached (max: {max})")]
    DeviceLimit { max: u32 },
    #[error("sync not found")]
    NotFound,
    #[error("sync revoked")]
    Revoked,
    #[error("version mismatch (current: {current_version})")]
    VersionMismatch { current_version: u64 },
    #[error("storage full")]
    StorageFull,
    #[error("io: {0}")]
    Io(io::Error),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VesperGetOutcome {
    Found { version: u64, blob: Vec<u8> },
    NotModified { version: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VesperPutOutcome {
    pub version: u64,
    pub created: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct VesperPutRequest<'a> {
    pub token: &'a str,
    pub device_id: Option<&'a str>,
    pub label: Option<&'a str>,
    pub expected_version: u64,
    pub revoke: bool,
    pub created_by: &'a str,
    pub blob: &'a [u8],
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VesperDeviceInfo {
    pub id: String,
    pub seen: i64,
    pub you: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VesperDeviceList {
    pub max: u32,
    pub idle: i64,
    pub now: i64,
    pub devices: Vec<VesperDeviceInfo>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VesperSweepStats {
    pub scanned: usize,
    pub removed_expired: usize,
    pub removed_orphan_blobs: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct VesperDeviceRecord {
    hash: String,
    seen: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct VesperRemovedDeviceRecord {
    hash: String,
    until: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct VesperSyncMeta {
    version: u64,
    token_sha256: String,
    revoked: bool,
    created_by: String,
    created: i64,
    last_access: i64,
    #[serde(default)]
    devices: Vec<VesperDeviceRecord>,
    #[serde(default)]
    removed: Vec<VesperRemovedDeviceRecord>,
}

fn is_base64url(value: &str) -> bool { value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') }

fn validate_base64url_range(
    value: &str,
    min_len: usize,
    max_len: usize,
    field: &'static str,
) -> Result<(), VesperSyncError> {
    if !(min_len..=max_len).contains(&value.len()) || !is_base64url(value) {
        return Err(VesperSyncError::InvalidInput(field));
    }
    Ok(())
}

/// Validates a sync identifier (`[A-Za-z0-9_-]`, 22..=64 bytes).
pub fn validate_sync_id(sync_id: &str) -> Result<(), VesperSyncError> {
    validate_base64url_range(sync_id, SYNC_ID_MIN_LEN, SYNC_ID_MAX_LEN, "sync_id")
}

/// Validates a vault write token (`[A-Za-z0-9_-]`, 32..=128 bytes).
pub fn validate_token(token: &str) -> Result<(), VesperSyncError> {
    validate_base64url_range(token, TOKEN_MIN_LEN, TOKEN_MAX_LEN, "token")
}

/// Validates a device identifier (`[A-Za-z0-9_-]`, 16..=64 bytes).
pub fn validate_device_id(device_id: &str) -> Result<(), VesperSyncError> {
    validate_base64url_range(device_id, DEVICE_ID_MIN_LEN, DEVICE_ID_MAX_LEN, "device_id")
}

/// Validates a sealed device label (`[A-Za-z0-9_-]`, 40..=600 bytes).
pub fn validate_device_label(label: &str) -> Result<(), VesperSyncError> {
    validate_base64url_range(label, DEVICE_LABEL_MIN_LEN, DEVICE_LABEL_MAX_LEN, "device_label")
}

/// Validates a device slot identifier (`[0-9a-f]{32}`).
pub fn validate_device_slot(slot: &str) -> Result<(), VesperSyncError> {
    if slot.len() != DEVICE_SLOT_HEX_LEN || !slot.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(VesperSyncError::InvalidInput("slot"));
    }
    Ok(())
}

/// Validates the encrypted blob size (`29..=4_194_304` bytes).
pub fn validate_blob_size(len: usize) -> Result<(), VesperSyncError> {
    if len < MIN_BLOB_BYTES {
        return Err(VesperSyncError::InvalidInput("blob"));
    }
    if len > MAX_BLOB_BYTES {
        return Err(VesperSyncError::PayloadTooLarge);
    }
    Ok(())
}

/// Formats a numeric sync version as a strong HTTP `ETag` (`"<version>"`).
pub fn format_etag(version: u64) -> String { format!("\"{version}\"") }

/// Parses an `If-Match` / `If-None-Match` version header matching `^(?:W/)?"?(\d{1,12})"?$`.
pub fn parse_etag(raw: &str) -> Option<u64> {
    let mut s = raw.trim();
    if let Some(rest) = s.strip_prefix("W/") {
        s = rest;
    }
    s = s.strip_prefix('"').unwrap_or(s);
    s = s.strip_suffix('"').unwrap_or(s);
    if !(1..=VERSION_MAX_DIGITS).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IfNoneMatch {
    Any,
    Versions(Vec<u64>),
}

impl IfNoneMatch {
    #[must_use]
    pub fn matches(&self, version: u64) -> bool {
        match self {
            Self::Any => true,
            Self::Versions(versions) => versions.contains(&version),
        }
    }
}

/// Parses an `If-None-Match` header: `*` or a comma-separated list of entity tags
/// (split only outside quotes), each parsed with [`parse_etag`].
#[must_use]
pub fn parse_if_none_match(raw: &str) -> Option<IfNoneMatch> {
    let mut parts = Vec::new();
    let mut in_quotes = false;
    let mut start = 0usize;
    for (idx, ch) in raw.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                parts.push(&raw[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&raw[start..]);

    let mut versions = Vec::new();
    for part in parts {
        let item = part.trim();
        if item == "*" {
            return Some(IfNoneMatch::Any);
        }
        if let Some(version) = parse_etag(item) {
            versions.push(version);
        }
    }
    (!versions.is_empty()).then_some(IfNoneMatch::Versions(versions))
}

/// Computes the lowercase hex SHA-256 directory name for `sync_id`.
#[must_use]
pub fn sync_dir_name(sync_id: &str) -> String { sha256_hex(sync_id.as_bytes()) }

/// Computes the lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// Computes the truncated 32-character lowercase hex SHA-256 digest used as a device slot identifier.
pub fn device_hash_hex(device_id: &str) -> String {
    let mut hash = sha256_hex(device_id.as_bytes());
    hash.truncate(DEVICE_SLOT_HEX_LEN);
    hash
}

fn map_io_error(err: io::Error) -> VesperSyncError {
    if err.kind() == io::ErrorKind::StorageFull {
        VesperSyncError::StorageFull
    } else {
        VesperSyncError::Io(err)
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct VesperAtomicWriteOps;

impl AtomicWriteOps for VesperAtomicWriteOps {
    async fn write_temp(&self, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
        RealAtomicWriteOps.write_temp(tmp, content).await
    }

    async fn sync_file(&self, tmp: &Path) -> Result<(), AtomicWriteError> {
        #[cfg(unix)]
        let file = tokio::fs::File::open(tmp).await;
        #[cfg(not(unix))]
        let file = tokio::fs::OpenOptions::new().write(true).open(tmp).await;
        file.map_err(|e| AtomicWriteError::new(AtomicWriteStage::SyncFile, e))?
            .sync_all()
            .await
            .map_err(|e| AtomicWriteError::new(AtomicWriteStage::SyncFile, e))
    }

    async fn rename(&self, tmp: &Path, final_path: &Path) -> Result<(), AtomicWriteError> {
        RealAtomicWriteOps.rename(tmp, final_path).await
    }

    async fn sync_parent(&self, parent: &Path) -> Result<(), AtomicWriteError> {
        #[cfg(unix)]
        {
            tokio::fs::File::open(parent)
                .await
                .map_err(|e| AtomicWriteError::new(AtomicWriteStage::SyncParent, e))?
                .sync_all()
                .await
                .map_err(|e| AtomicWriteError::new(AtomicWriteStage::SyncParent, e))
        }
        #[cfg(not(unix))]
        {
            let _ = parent;
            Ok(())
        }
    }
}

fn sync_paths(root_dir: &Path, sync_id: &str) -> (PathBuf, PathBuf) {
    let sync_dir = root_dir.join(sync_dir_name(sync_id));
    let meta_path = sync_dir.join(META_FILE_NAME);
    (sync_dir, meta_path)
}

fn blob_file_name(version: u64) -> String { format!("blob-{version}.bin") }

fn blob_path(sync_dir: &Path, version: u64) -> PathBuf { sync_dir.join(blob_file_name(version)) }

const fn retention_window_secs(meta: &VesperSyncMeta) -> i64 {
    if meta.revoked {
        SYNC_REVOKED_RETENTION_SECS
    } else {
        SYNC_RETENTION_SECS.saturating_add(SYNC_TOUCH_SECS)
    }
}

const fn is_sync_expired(meta: &VesperSyncMeta, now: i64) -> bool {
    meta.last_access.saturating_add(retention_window_secs(meta)) <= now
}

const fn is_device_idle(device: &VesperDeviceRecord, now: i64) -> bool {
    device.seen.saturating_add(DEVICE_IDLE_SECS).saturating_add(SYNC_DEVICE_TOUCH_SECS) <= now
}

const fn is_removed_expired(removed: &VesperRemovedDeviceRecord, now: i64) -> bool { removed.until <= now }

fn prune_meta(meta: &mut VesperSyncMeta, now: i64) -> bool {
    let dev_before = meta.devices.len();
    let rem_before = meta.removed.len();
    meta.devices.retain(|device| !is_device_idle(device, now));
    meta.removed.retain(|entry| !is_removed_expired(entry, now));
    meta.devices.len() != dev_before || meta.removed.len() != rem_before
}

fn is_device_removed(meta: &VesperSyncMeta, device_hash: &str) -> bool {
    meta.removed.iter().any(|entry| entry.hash == device_hash)
}

fn verify_token(meta: &VesperSyncMeta, token: &str) -> Result<(), VesperSyncError> {
    let token_hash = sha256_hex(token.as_bytes());
    if !constant_time_eq(meta.token_sha256.as_bytes(), token_hash.as_bytes()) {
        return Err(VesperSyncError::WrongToken);
    }
    Ok(())
}

fn validate_optional_device_id(device_id: Option<&str>) -> Result<Option<String>, VesperSyncError> {
    let Some(id) = device_id else {
        return Ok(None);
    };
    validate_device_id(id)?;
    Ok(Some(device_hash_hex(id)))
}

fn filter_valid_label(label: Option<&str>) -> Option<&str> { label.filter(|l| validate_device_label(l).is_ok()) }

fn device_limit_reached(meta: &VesperSyncMeta, device_hash: &str) -> bool {
    let max = MAX_DEVICES as usize;
    max > 0 && !meta.devices.iter().any(|d| d.hash == device_hash) && meta.devices.len() >= max
}

/// Checks device blocklist/limit and records `seen` + optional `label`.
/// Returns `true` if `meta.devices` changed in a way that should be persisted.
fn check_and_record_device(
    meta: &mut VesperSyncMeta,
    device_hash: &str,
    label: Option<&str>,
    now: i64,
) -> Result<bool, VesperSyncError> {
    if is_device_removed(meta, device_hash) {
        return Err(VesperSyncError::DeviceRemoved);
    }
    if device_limit_reached(meta, device_hash) {
        return Err(VesperSyncError::DeviceLimit { max: MAX_DEVICES });
    }
    if let Some(existing) = meta.devices.iter_mut().find(|device| device.hash == device_hash) {
        let relabel = label.is_some_and(|new_label| existing.label.as_deref() != Some(new_label));
        if relabel {
            existing.label = label.map(str::to_owned);
        }
        if !relabel && now.saturating_sub(existing.seen) < SYNC_DEVICE_TOUCH_SECS {
            return Ok(false);
        }
        existing.seen = now;
        return Ok(true);
    }
    meta.devices.push(VesperDeviceRecord { hash: device_hash.to_owned(), seen: now, label: label.map(str::to_owned) });
    Ok(true)
}

async fn reject_if_symlink(path: &Path, expect_file: bool) -> Result<bool, VesperSyncError> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(meta) => {
            let valid_kind = if expect_file { meta.is_file() } else { meta.is_dir() };
            if meta.file_type().is_symlink() || !valid_kind {
                return Err(VesperSyncError::Io(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsafe vesper sync path: {}", path.display()),
                )));
            }
            Ok(true)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(map_io_error(err)),
    }
}

async fn remove_sync_dir_if_present(sync_dir: &Path) -> Result<bool, VesperSyncError> {
    match tokio::fs::remove_dir_all(sync_dir).await {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(map_io_error(err)),
    }
}

async fn remove_sync_dir(sync_dir: &Path) -> Result<(), VesperSyncError> {
    remove_sync_dir_if_present(sync_dir).await.map(|_| ())
}

async fn try_remove_sync_dir_in_sweep(sync_dir: &Path) -> bool {
    match remove_sync_dir_if_present(sync_dir).await {
        Ok(removed) => removed,
        Err(err) => {
            log::warn!("Failed to remove vesper sync directory {}: {err}", sync_dir.display());
            false
        }
    }
}

/// Loads `meta.json` under the caller's write lock, removes expired sync dirs,
/// and prunes expired device and removal entries.
async fn load_active_meta(
    sync_dir: &Path,
    meta_path: &Path,
    now: i64,
) -> Result<Option<(VesperSyncMeta, bool)>, VesperSyncError> {
    if !reject_if_symlink(sync_dir, false).await? {
        return Ok(None);
    }
    if !reject_if_symlink(meta_path, true).await? {
        return Ok(None);
    }
    let bytes = match tokio::fs::read(meta_path).await {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(map_io_error(err)),
    };
    let mut meta: VesperSyncMeta = serde_json::from_slice(&bytes).map_err(|err| {
        log::warn!("Corrupt vesper sync metadata {}: {err}", meta_path.display());
        VesperSyncError::Io(io::Error::other(err))
    })?;
    if is_sync_expired(&meta, now) {
        remove_sync_dir(sync_dir).await?;
        return Ok(None);
    }
    let pruned = prune_meta(&mut meta, now);
    Ok(Some((meta, pruned)))
}

async fn require_active_meta(
    sync_dir: &Path,
    meta_path: &Path,
    now: i64,
) -> Result<(VesperSyncMeta, bool), VesperSyncError> {
    load_active_meta(sync_dir, meta_path, now).await?.ok_or(VesperSyncError::NotFound)
}

async fn run_locked<F, Fut, T>(locks: &FileLockManager, lock_path: &Path, f: F) -> Result<T, VesperSyncError>
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: std::future::Future<Output = Result<T, VesperSyncError>> + Send + 'static,
    T: Send + 'static,
{
    let guard = locks.write_lock(lock_path).await;
    tokio::spawn(async move {
        let _guard = guard;
        f().await
    })
    .await
    .map_err(|err| VesperSyncError::Io(io::Error::other(err)))?
}

fn is_blob_file_name(file_name: &str) -> bool {
    file_name
        .strip_prefix("blob-")
        .and_then(|s| s.strip_suffix(".bin"))
        .is_some_and(|version_str| !version_str.is_empty() && version_str.bytes().all(|b| b.is_ascii_digit()))
}

async fn sum_total_blob_bytes(root_dir: &Path) -> Result<u64, VesperSyncError> {
    let mut dirs = match tokio::fs::read_dir(root_dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(map_io_error(err)),
    };
    let mut total = 0u64;
    while let Some(dir_entry) = dirs.next_entry().await.map_err(map_io_error)? {
        let Ok(dir_type) = dir_entry.file_type().await else {
            continue;
        };
        if !dir_type.is_dir() {
            continue;
        }
        let mut files = match tokio::fs::read_dir(dir_entry.path()).await {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(map_io_error(err)),
        };
        while let Some(file_entry) = files.next_entry().await.map_err(map_io_error)? {
            let Some(name) = file_entry.file_name().into_string().ok() else {
                continue;
            };
            if !is_blob_file_name(&name) {
                continue;
            }
            if let Ok(meta) = tokio::fs::symlink_metadata(file_entry.path()).await {
                if meta.is_file() {
                    total = total.saturating_add(meta.len());
                }
            }
        }
    }
    Ok(total)
}

async fn write_meta_with_ops<O: AtomicWriteOps>(
    meta_path: &Path,
    meta: &VesperSyncMeta,
    ops: &O,
) -> Result<(), VesperSyncError> {
    let bytes = serde_json::to_vec(meta).map_err(|err| VesperSyncError::Io(io::Error::other(err)))?;
    write_json_atomic_with_ops(meta_path, &bytes, ops).await.map_err(|err| map_io_error(io::Error::from(err)))
}

async fn cleanup_failed_put(sync_dir: &Path, new_blob: &Path, created_dir: bool) {
    let _ = tokio::fs::remove_file(new_blob).await;
    if created_dir {
        let _ = tokio::fs::remove_dir(sync_dir).await;
    }
}

/// Fetches the current encrypted blob (or `NotModified`) and records an optional caller device.
pub async fn get(
    root_dir: &Path,
    sync_id: &str,
    device_id: Option<&str>,
    label: Option<&str>,
    if_none_match: Option<IfNoneMatch>,
    clock: &VesperSyncClock,
    locks: &FileLockManager,
) -> Result<VesperGetOutcome, VesperSyncError> {
    let params = GetParams { device_id, label, if_none_match };
    get_with_ops(root_dir, sync_id, params, clock, locks, VesperAtomicWriteOps).await
}

struct GetParams<'a> {
    device_id: Option<&'a str>,
    label: Option<&'a str>,
    if_none_match: Option<IfNoneMatch>,
}

async fn get_with_ops<O: AtomicWriteOps + 'static>(
    root_dir: &Path,
    sync_id: &str,
    params: GetParams<'_>,
    clock: &VesperSyncClock,
    locks: &FileLockManager,
    ops: O,
) -> Result<VesperGetOutcome, VesperSyncError> {
    validate_sync_id(sync_id)?;
    let device_hash = validate_optional_device_id(params.device_id)?;
    let valid_label = filter_valid_label(params.label).map(str::to_owned);
    let if_none_match = params.if_none_match;
    let sync_id_owned = sync_id.to_owned();
    let clock = clock.clone();

    let (sync_dir, meta_path) = sync_paths(root_dir, sync_id);
    let lock_path = meta_path.clone();
    run_locked(locks, &lock_path, move || async move {
        let now = clock.now();
        let (mut meta, pruned) = require_active_meta(&sync_dir, &meta_path, now).await?;

        // Revoked syncs skip device checks and expiry renewal so offline devices still learn of the reset.
        let mut dirty = pruned;
        if !meta.revoked {
            if let Some(ref hash) = device_hash {
                if check_and_record_device(&mut meta, hash, valid_label.as_deref(), now)? {
                    dirty = true;
                }
            }
            if now.saturating_sub(meta.last_access) > SYNC_TOUCH_SECS {
                meta.last_access = now;
                dirty = true;
            }
        }

        let outcome = if if_none_match.as_ref().is_some_and(|inm| inm.matches(meta.version)) {
            VesperGetOutcome::NotModified { version: meta.version }
        } else {
            let blob_file = blob_path(&sync_dir, meta.version);
            if !reject_if_symlink(&blob_file, true).await? {
                return Err(VesperSyncError::Io(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("missing vesper sync blob: {}", blob_file.display()),
                )));
            }
            let blob = tokio::fs::read(&blob_file).await.map_err(map_io_error)?;
            VesperGetOutcome::Found { version: meta.version, blob }
        };

        if dirty {
            if let Err(err) = write_meta_with_ops(&meta_path, &meta, &ops).await {
                log::warn!("Failed to update vesper sync metadata for '{sync_id_owned}': {err}");
            }
        }
        Ok(outcome)
    })
    .await
}

async fn existing_blob_size(sync_dir: &Path, old_version: u64) -> u64 {
    if old_version == 0 {
        return 0;
    }
    match tokio::fs::symlink_metadata(blob_path(sync_dir, old_version)).await {
        Ok(file_meta) if file_meta.is_file() => file_meta.len(),
        _ => 0,
    }
}

async fn create_dir_if_missing(dir: &Path) -> Result<bool, VesperSyncError> {
    match tokio::fs::create_dir(dir).await {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
            let _ = reject_if_symlink(dir, false).await?;
            Ok(false)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            tokio::fs::create_dir_all(dir).await.map_err(map_io_error)?;
            Ok(true)
        }
        Err(err) => Err(map_io_error(err)),
    }
}

async fn ensure_put_dirs_durable<O: AtomicWriteOps>(
    root_dir: &Path,
    sync_dir: &Path,
    ops: &O,
) -> Result<bool, VesperSyncError> {
    let created_root = create_dir_if_missing(root_dir).await?;
    if created_root {
        if let Some(storage_dir) = root_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Err(err) = ops.sync_parent(storage_dir).await {
                let _ = tokio::fs::remove_dir(root_dir).await;
                return Err(map_io_error(io::Error::from(err)));
            }
        }
    }
    let created_sync_dir = match create_dir_if_missing(sync_dir).await {
        Ok(created) => created,
        Err(err) => {
            if created_root {
                let _ = tokio::fs::remove_dir(root_dir).await;
            }
            return Err(err);
        }
    };
    if created_sync_dir {
        if let Some(parent) = sync_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            if let Err(err) = ops.sync_parent(parent).await {
                let _ = tokio::fs::remove_dir(sync_dir).await;
                if created_root {
                    let _ = tokio::fs::remove_dir(root_dir).await;
                }
                return Err(map_io_error(io::Error::from(err)));
            }
        }
    }
    Ok(created_sync_dir)
}

async fn commit_put_files<O: AtomicWriteOps>(
    root_dir: &Path,
    sync_dir: &Path,
    meta_path: &Path,
    meta: &VesperSyncMeta,
    blob: &[u8],
    old_version: u64,
    ops: &O,
) -> Result<(), VesperSyncError> {
    let created_sync_dir = ensure_put_dirs_durable(root_dir, sync_dir, ops).await?;
    // Crash-safe commit order: write durable new blob, commit durable meta.json, then delete old blob.
    let new_blob = blob_path(sync_dir, meta.version);
    if let Err(err) = write_file_atomic_with_ops(&new_blob, blob, ops).await {
        cleanup_failed_put(sync_dir, &new_blob, created_sync_dir).await;
        return Err(map_io_error(io::Error::from(err)));
    }
    let meta_bytes = match serde_json::to_vec(meta) {
        Ok(bytes) => bytes,
        Err(err) => {
            cleanup_failed_put(sync_dir, &new_blob, created_sync_dir).await;
            return Err(VesperSyncError::Io(io::Error::other(err)));
        }
    };
    if let Err(err) = write_json_atomic_with_ops(meta_path, &meta_bytes, ops).await {
        // If SyncParent failed, meta.json was already renamed and points to meta.version; keep new_blob.
        if err.stage != AtomicWriteStage::SyncParent {
            cleanup_failed_put(sync_dir, &new_blob, created_sync_dir).await;
        }
        return Err(map_io_error(io::Error::from(err)));
    }
    if old_version > 0 {
        let old_blob = blob_path(sync_dir, old_version);
        if let Err(err) = tokio::fs::remove_file(&old_blob).await {
            if err.kind() != io::ErrorKind::NotFound {
                log::warn!("Failed to remove old vesper sync blob {}: {err}", old_blob.display());
            }
        }
    }
    Ok(())
}

/// Creates (`expected_version == 0`) or updates a sync blob with CAS version checking.
pub async fn put(
    root_dir: &Path,
    sync_id: &str,
    request: VesperPutRequest<'_>,
    clock: &VesperSyncClock,
    locks: &FileLockManager,
) -> Result<VesperPutOutcome, VesperSyncError> {
    put_with_ops(root_dir, sync_id, request, clock, locks, VesperAtomicWriteOps, MAX_TOTAL_BLOB_BYTES).await
}

async fn put_with_ops<O: AtomicWriteOps + 'static>(
    root_dir: &Path,
    sync_id: &str,
    request: VesperPutRequest<'_>,
    clock: &VesperSyncClock,
    locks: &FileLockManager,
    ops: O,
    max_total_blob_bytes: u64,
) -> Result<VesperPutOutcome, VesperSyncError> {
    validate_sync_id(sync_id)?;
    validate_token(request.token)?;
    let valid_label = filter_valid_label(request.label).map(str::to_owned);
    validate_blob_size(request.blob.len())?;

    let root_dir_owned = root_dir.to_path_buf();
    let token = request.token.to_owned();
    let device_id = request.device_id.map(str::to_owned);
    let expected_version = request.expected_version;
    let revoke = request.revoke;
    let created_by = request.created_by.to_owned();
    let blob = request.blob.to_vec();
    let clock = clock.clone();
    let locks_for_budget = locks.clone();

    let (sync_dir, meta_path) = sync_paths(root_dir, sync_id);
    let lock_path = meta_path.clone();
    run_locked(locks, &lock_path, move || async move {
        let now = clock.now();
        let existing = load_active_meta(&sync_dir, &meta_path, now).await?;
        let (created, old_version, meta) = match existing {
            None => {
                if expected_version != 0 {
                    return Err(VesperSyncError::VersionMismatch { current_version: 0 });
                }
                let devices = if revoke {
                    Vec::new()
                } else if let Some(hash) = validate_optional_device_id(device_id.as_deref())? {
                    vec![VesperDeviceRecord { hash, seen: now, label: valid_label }]
                } else {
                    Vec::new()
                };
                let meta = VesperSyncMeta {
                    version: 1,
                    token_sha256: sha256_hex(token.as_bytes()),
                    revoked: revoke,
                    created_by,
                    created: now,
                    last_access: now,
                    devices,
                    removed: Vec::new(),
                };
                (true, 0, meta)
            }
            Some((mut meta, _pruned)) => {
                verify_token(&meta, &token)?;
                if meta.revoked {
                    return Err(VesperSyncError::Revoked);
                }
                if expected_version != meta.version {
                    return Err(VesperSyncError::VersionMismatch { current_version: meta.version });
                }
                if revoke {
                    meta.revoked = true;
                    meta.devices.clear();
                    meta.removed.clear();
                } else if let Some(hash) = validate_optional_device_id(device_id.as_deref())? {
                    check_and_record_device(&mut meta, &hash, valid_label.as_deref(), now)?;
                }
                let old_version = meta.version;
                let new_version = old_version.checked_add(1).ok_or_else(|| {
                    VesperSyncError::Io(io::Error::new(io::ErrorKind::InvalidData, "sync version overflow"))
                })?;
                meta.version = new_version;
                meta.last_access = now;
                (false, old_version, meta)
            }
        };

        let new_blob_size = u64::try_from(blob.len()).unwrap_or(u64::MAX);
        let old_blob_size = existing_blob_size(&sync_dir, old_version).await;
        // Lock order is always per-sync first, then root-wide budget (held only for growing writes).
        let _budget_guard = if new_blob_size > old_blob_size {
            let guard = locks_for_budget.write_lock_str(BUDGET_LOCK_KEY).await;
            let total = sum_total_blob_bytes(&root_dir_owned).await?;
            if total.saturating_sub(old_blob_size).saturating_add(new_blob_size) > max_total_blob_bytes {
                return Err(VesperSyncError::StorageFull);
            }
            Some(guard)
        } else {
            None
        };

        commit_put_files(&root_dir_owned, &sync_dir, &meta_path, &meta, &blob, old_version, &ops).await?;

        Ok(VesperPutOutcome { version: meta.version, created })
    })
    .await
}

/// Deletes an entire sync directory after verifying the vault token. Works on revoked syncs.
pub async fn delete_sync(
    root_dir: &Path,
    sync_id: &str,
    token: &str,
    clock: &VesperSyncClock,
    locks: &FileLockManager,
) -> Result<(), VesperSyncError> {
    validate_sync_id(sync_id)?;
    validate_token(token)?;

    let token_owned = token.to_owned();
    let clock = clock.clone();
    let (sync_dir, meta_path) = sync_paths(root_dir, sync_id);
    let lock_path = meta_path.clone();
    run_locked(locks, &lock_path, move || async move {
        let now = clock.now();
        let (meta, _) = require_active_meta(&sync_dir, &meta_path, now).await?;
        verify_token(&meta, &token_owned)?;
        remove_sync_dir(&sync_dir).await
    })
    .await
}

/// Frees the caller device's slot without adding it to the removed-device blocklist.
/// Succeeds even if the device is not listed or the sync is revoked.
pub async fn free_device(
    root_dir: &Path,
    sync_id: &str,
    token: &str,
    device_id: &str,
    clock: &VesperSyncClock,
    locks: &FileLockManager,
) -> Result<(), VesperSyncError> {
    validate_sync_id(sync_id)?;
    validate_token(token)?;
    validate_device_id(device_id)?;

    let token_owned = token.to_owned();
    let device_hash = device_hash_hex(device_id);
    let clock = clock.clone();
    let (sync_dir, meta_path) = sync_paths(root_dir, sync_id);
    let lock_path = meta_path.clone();
    run_locked(locks, &lock_path, move || async move {
        let now = clock.now();
        let (mut meta, _) = require_active_meta(&sync_dir, &meta_path, now).await?;
        verify_token(&meta, &token_owned)?;

        let prev_len = meta.devices.len();
        meta.devices.retain(|device| device.hash != device_hash);
        if meta.devices.len() != prev_len {
            write_meta_with_ops(&meta_path, &meta, &VesperAtomicWriteOps).await?;
        }
        Ok(())
    })
    .await
}

/// Returns the active device list sorted by `seen` descending without recording the caller.
/// Absent or malformed `device_id` sets `you` to `false` for all entries.
pub async fn list_devices(
    root_dir: &Path,
    sync_id: &str,
    token: &str,
    device_id: Option<&str>,
    clock: &VesperSyncClock,
    locks: &FileLockManager,
) -> Result<VesperDeviceList, VesperSyncError> {
    validate_sync_id(sync_id)?;
    validate_token(token)?;

    let token_owned = token.to_owned();
    let caller_hash = device_id.filter(|id| validate_device_id(id).is_ok()).map(device_hash_hex);
    let clock = clock.clone();
    let (sync_dir, meta_path) = sync_paths(root_dir, sync_id);
    let lock_path = meta_path.clone();
    run_locked(locks, &lock_path, move || async move {
        let now = clock.now();
        let (mut meta, _) = require_active_meta(&sync_dir, &meta_path, now).await?;
        verify_token(&meta, &token_owned)?;
        if meta.revoked {
            return Err(VesperSyncError::Revoked);
        }

        meta.devices.sort_by(|a, b| b.seen.cmp(&a.seen).then_with(|| a.hash.cmp(&b.hash)));
        let devices = meta
            .devices
            .into_iter()
            .map(|device| VesperDeviceInfo {
                you: caller_hash.as_deref() == Some(device.hash.as_str()),
                id: device.hash,
                seen: device.seen,
                label: device.label,
            })
            .collect();

        Ok(VesperDeviceList { max: MAX_DEVICES, idle: DEVICE_IDLE_SECS, now, devices })
    })
    .await
}

/// Removes a device slot by its hash (if present) and blocks it for 30 days.
pub async fn remove_device(
    root_dir: &Path,
    sync_id: &str,
    token: &str,
    slot: &str,
    clock: &VesperSyncClock,
    locks: &FileLockManager,
) -> Result<(), VesperSyncError> {
    validate_sync_id(sync_id)?;
    validate_token(token)?;
    validate_device_slot(slot)?;

    let token_owned = token.to_owned();
    let slot_owned = slot.to_owned();
    let clock = clock.clone();
    let (sync_dir, meta_path) = sync_paths(root_dir, sync_id);
    let lock_path = meta_path.clone();
    run_locked(locks, &lock_path, move || async move {
        let now = clock.now();
        let (mut meta, _) = require_active_meta(&sync_dir, &meta_path, now).await?;
        verify_token(&meta, &token_owned)?;
        if meta.revoked {
            return Err(VesperSyncError::Revoked);
        }

        meta.devices.retain(|device| device.hash != slot_owned);
        let until = now.saturating_add(REMOVED_DEVICE_BLOCK_SECS);
        if let Some(existing) = meta.removed.iter_mut().find(|entry| entry.hash == slot_owned) {
            existing.until = until;
        } else {
            meta.removed.push(VesperRemovedDeviceRecord { hash: slot_owned, until });
        }

        write_meta_with_ops(&meta_path, &meta, &VesperAtomicWriteOps).await
    })
    .await
}

fn is_orphan_blob_or_temp(file_name: &str, active_blob_name: &str) -> (bool, bool) {
    if file_name == active_blob_name {
        return (false, false);
    }
    if is_blob_file_name(file_name) {
        return (true, true);
    }
    if file_name.starts_with('.') && file_name.contains(".tmp-") {
        return (true, false);
    }
    (false, false)
}

async fn clean_orphan_files(sync_dir: &Path, active_version: u64) -> Result<usize, VesperSyncError> {
    let active_blob_name = blob_file_name(active_version);
    let mut entries = match tokio::fs::read_dir(sync_dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(map_io_error(err)),
    };
    let mut removed_blobs = 0usize;
    while let Some(entry) = entries.next_entry().await.map_err(map_io_error)? {
        let Ok(file_type) = entry.file_type().await else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let Some(name) = entry.file_name().into_string().ok() else {
            continue;
        };
        let (should_delete, is_blob) = is_orphan_blob_or_temp(&name, &active_blob_name);
        if !should_delete {
            continue;
        }
        match tokio::fs::remove_file(entry.path()).await {
            Ok(()) => {
                if is_blob {
                    removed_blobs += 1;
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(map_io_error(err)),
        }
    }
    Ok(removed_blobs)
}

async fn sweep_sync_dir<O: AtomicWriteOps>(sync_dir: &Path, meta_path: &Path, now: i64, ops: &O) -> VesperSweepStats {
    let mut stats = VesperSweepStats::default();
    match reject_if_symlink(sync_dir, false).await {
        Ok(false) => return stats,
        Ok(true) => {}
        Err(err) => {
            log::warn!("Skipping unsafe vesper sync directory {}: {err}", sync_dir.display());
            return stats;
        }
    }
    stats.scanned = 1;

    match reject_if_symlink(meta_path, true).await {
        Ok(false) => {
            if try_remove_sync_dir_in_sweep(sync_dir).await {
                stats.removed_expired = 1;
            }
            return stats;
        }
        Ok(true) => {}
        Err(err) => {
            log::warn!("Skipping unsafe vesper sync metadata {}: {err}", meta_path.display());
            return stats;
        }
    }

    let bytes = match tokio::fs::read(meta_path).await {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return stats,
        Err(err) => {
            log::warn!("Failed to read vesper sync metadata {}: {err}", meta_path.display());
            return stats;
        }
    };
    let meta: VesperSyncMeta = match serde_json::from_slice(&bytes) {
        Ok(meta) => meta,
        Err(err) => {
            log::warn!("Skipping corrupt vesper sync metadata {}: {err}", meta_path.display());
            return stats;
        }
    };

    if is_sync_expired(&meta, now) {
        if try_remove_sync_dir_in_sweep(sync_dir).await {
            stats.removed_expired = 1;
        }
    } else if let Err(err) = ops.sync_parent(sync_dir).await {
        log::warn!(
            "Skipping orphan cleanup for vesper sync directory {} after fsync failure: {err}",
            sync_dir.display()
        );
    } else {
        match clean_orphan_files(sync_dir, meta.version).await {
            Ok(removed) => stats.removed_orphan_blobs = removed,
            Err(err) => {
                log::warn!("Failed to clean orphan vesper sync files in {}: {err}", sync_dir.display());
            }
        }
    }
    stats
}

/// Sweeps expired sync directories and orphan blob/temp files under `root_dir`.
pub async fn sweep_expired(
    root_dir: &Path,
    clock: &VesperSyncClock,
    locks: &FileLockManager,
) -> Result<VesperSweepStats, VesperSyncError> {
    sweep_expired_with_ops(root_dir, clock, locks, VesperAtomicWriteOps).await
}

async fn sweep_expired_with_ops<O: AtomicWriteOps + Clone + 'static>(
    root_dir: &Path,
    clock: &VesperSyncClock,
    locks: &FileLockManager,
    ops: O,
) -> Result<VesperSweepStats, VesperSyncError> {
    let mut entries = match tokio::fs::read_dir(root_dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(VesperSweepStats::default()),
        Err(err) => return Err(map_io_error(err)),
    };

    let mut stats = VesperSweepStats::default();
    while let Some(entry) = entries.next_entry().await.map_err(map_io_error)? {
        let Ok(file_type) = entry.file_type().await else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }

        let sync_dir = entry.path();
        let meta_path = sync_dir.join(META_FILE_NAME);
        let lock_path = meta_path.clone();
        let clock_clone = clock.clone();
        let ops_clone = ops.clone();
        let step_stats = run_locked(locks, &lock_path, move || async move {
            let now = clock_clone.now();
            Ok(sweep_sync_dir(&sync_dir, &meta_path, now, &ops_clone).await)
        })
        .await?;
        stats.scanned += step_stats.scanned;
        stats.removed_expired += step_stats.removed_expired;
        stats.removed_orphan_blobs += step_stats.removed_orphan_blobs;
    }

    Ok(stats)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use tempfile::TempDir;
    use tuliprox_core::utils::atomic_json_store::{AtomicWriteError, AtomicWriteStage};

    const SYNC_ID: &str = "sync_id_0123456789_abcde";
    const TOKEN: &str = "vault_token_0123456789_abcdefghij";
    const OTHER_TOKEN: &str = "other_token_0123456789_abcdefghij";
    const DEVICE_A: &str = "device_a_0123456789";
    const DEVICE_B: &str = "device_b_0123456789";
    const DEVICE_C: &str = "device_c_0123456789";
    const LABEL_A: &str = "sealed_label_a_0123456789_0123456789_0123456789";
    const LABEL_B: &str = "sealed_label_b_0123456789_0123456789_0123456789";
    const NOW: i64 = 1_800_000_000;

    fn sample_blob(tag: u8, len: usize) -> Vec<u8> { vec![tag; len] }

    fn put_req<'a>(
        token: &'a str,
        device_id: Option<&'a str>,
        label: Option<&'a str>,
        expected_version: u64,
        blob: &'a [u8],
    ) -> VesperPutRequest<'a> {
        VesperPutRequest { token, device_id, label, expected_version, revoke: false, created_by: "alice", blob }
    }

    async fn get(
        root_dir: &Path,
        sync_id: &str,
        device_id: Option<&str>,
        label: Option<&str>,
        if_none_match: Option<IfNoneMatch>,
        now: i64,
        locks: &FileLockManager,
    ) -> Result<VesperGetOutcome, VesperSyncError> {
        super::get(root_dir, sync_id, device_id, label, if_none_match, &VesperSyncClock::fixed(now), locks).await
    }

    async fn get_with_ops<O: AtomicWriteOps + 'static>(
        root_dir: &Path,
        sync_id: &str,
        params: GetParams<'_>,
        now: i64,
        locks: &FileLockManager,
        ops: O,
    ) -> Result<VesperGetOutcome, VesperSyncError> {
        super::get_with_ops(root_dir, sync_id, params, &VesperSyncClock::fixed(now), locks, ops).await
    }

    async fn put(
        root_dir: &Path,
        sync_id: &str,
        request: VesperPutRequest<'_>,
        now: i64,
        locks: &FileLockManager,
    ) -> Result<VesperPutOutcome, VesperSyncError> {
        super::put(root_dir, sync_id, request, &VesperSyncClock::fixed(now), locks).await
    }

    async fn put_with_ops<O: AtomicWriteOps + 'static>(
        root_dir: &Path,
        sync_id: &str,
        request: VesperPutRequest<'_>,
        now: i64,
        locks: &FileLockManager,
        ops: O,
        max_total_blob_bytes: u64,
    ) -> Result<VesperPutOutcome, VesperSyncError> {
        super::put_with_ops(root_dir, sync_id, request, &VesperSyncClock::fixed(now), locks, ops, max_total_blob_bytes)
            .await
    }

    async fn delete_sync(
        root_dir: &Path,
        sync_id: &str,
        token: &str,
        now: i64,
        locks: &FileLockManager,
    ) -> Result<(), VesperSyncError> {
        super::delete_sync(root_dir, sync_id, token, &VesperSyncClock::fixed(now), locks).await
    }

    async fn free_device(
        root_dir: &Path,
        sync_id: &str,
        token: &str,
        device_id: &str,
        now: i64,
        locks: &FileLockManager,
    ) -> Result<(), VesperSyncError> {
        super::free_device(root_dir, sync_id, token, device_id, &VesperSyncClock::fixed(now), locks).await
    }

    async fn list_devices(
        root_dir: &Path,
        sync_id: &str,
        token: &str,
        device_id: Option<&str>,
        now: i64,
        locks: &FileLockManager,
    ) -> Result<VesperDeviceList, VesperSyncError> {
        super::list_devices(root_dir, sync_id, token, device_id, &VesperSyncClock::fixed(now), locks).await
    }

    async fn remove_device(
        root_dir: &Path,
        sync_id: &str,
        token: &str,
        slot: &str,
        now: i64,
        locks: &FileLockManager,
    ) -> Result<(), VesperSyncError> {
        super::remove_device(root_dir, sync_id, token, slot, &VesperSyncClock::fixed(now), locks).await
    }

    async fn sweep_expired(
        root_dir: &Path,
        now: i64,
        locks: &FileLockManager,
    ) -> Result<VesperSweepStats, VesperSyncError> {
        super::sweep_expired(root_dir, &VesperSyncClock::fixed(now), locks).await
    }

    #[test]
    fn validation_accepts_bounds_and_rejects_invalid_inputs() {
        // Sync id: 22..=64 base64url
        assert_eq!(validate_sync_id(&"a".repeat(22)).ok(), Some(()));
        assert_eq!(validate_sync_id(&"a".repeat(64)).ok(), Some(()));
        assert_eq!(validate_sync_id("A-z_09_123456789012345").ok(), Some(()));
        assert!(matches!(validate_sync_id(&"a".repeat(21)), Err(VesperSyncError::InvalidInput("sync_id"))));
        assert!(matches!(validate_sync_id(&"a".repeat(65)), Err(VesperSyncError::InvalidInput("sync_id"))));
        for bad in [
            "../evil_sync_id_0123456789",
            "bad/sync_id_0123456789012",
            "bad=sync_id_0123456789012",
            "bad+sync_id_0123456789012",
        ] {
            assert!(matches!(validate_sync_id(bad), Err(VesperSyncError::InvalidInput("sync_id"))));
        }

        // Token: 32..=128 base64url
        assert_eq!(validate_token(&"t".repeat(32)).ok(), Some(()));
        assert_eq!(validate_token(&"t".repeat(128)).ok(), Some(()));
        assert!(matches!(validate_token(&"t".repeat(31)), Err(VesperSyncError::InvalidInput("token"))));
        assert!(matches!(validate_token(&"t".repeat(129)), Err(VesperSyncError::InvalidInput("token"))));
        assert!(matches!(
            validate_token("token_with_invalid_char=_0123456789"),
            Err(VesperSyncError::InvalidInput("token"))
        ));

        // Device id: 16..=64 base64url
        assert_eq!(validate_device_id(&"d".repeat(16)).ok(), Some(()));
        assert_eq!(validate_device_id(&"d".repeat(64)).ok(), Some(()));
        assert!(matches!(validate_device_id(&"d".repeat(15)), Err(VesperSyncError::InvalidInput("device_id"))));
        assert!(matches!(validate_device_id(&"d".repeat(65)), Err(VesperSyncError::InvalidInput("device_id"))));
        assert!(matches!(validate_device_id("device_id_bad/01"), Err(VesperSyncError::InvalidInput("device_id"))));

        // Device slot: 32 lowercase hex chars
        let valid_slot = device_hash_hex(DEVICE_A);
        assert_eq!(valid_slot.len(), 32);
        assert_eq!(validate_device_slot(&valid_slot).ok(), Some(()));
        assert!(matches!(validate_device_slot("XYZ"), Err(VesperSyncError::InvalidInput("slot"))));
        assert!(matches!(validate_device_slot(&valid_slot.to_uppercase()), Err(VesperSyncError::InvalidInput("slot"))));
        assert!(matches!(validate_device_slot(&"0".repeat(31)), Err(VesperSyncError::InvalidInput("slot"))));
        assert!(matches!(validate_device_slot(&"0".repeat(33)), Err(VesperSyncError::InvalidInput("slot"))));

        // Device label: 40..=600 base64url
        assert_eq!(validate_device_label(&"l".repeat(40)).ok(), Some(()));
        assert_eq!(validate_device_label(&"l".repeat(600)).ok(), Some(()));
        assert!(matches!(validate_device_label(&"l".repeat(39)), Err(VesperSyncError::InvalidInput("device_label"))));
        assert!(matches!(validate_device_label(&"l".repeat(601)), Err(VesperSyncError::InvalidInput("device_label"))));
        assert!(matches!(
            validate_device_label("label_bad_char!_0123456789_0123456789_0123456"),
            Err(VesperSyncError::InvalidInput("device_label"))
        ));

        // Blob size: 29..=4 MiB
        assert_eq!(validate_blob_size(MIN_BLOB_BYTES).ok(), Some(()));
        assert_eq!(validate_blob_size(MAX_BLOB_BYTES).ok(), Some(()));
        assert!(matches!(validate_blob_size(MIN_BLOB_BYTES - 1), Err(VesperSyncError::InvalidInput("blob"))));
        assert!(matches!(validate_blob_size(MAX_BLOB_BYTES + 1), Err(VesperSyncError::PayloadTooLarge)));

        // ETag helpers (strong, weak, unquoted, up to 12 digits)
        assert_eq!(format_etag(7), "\"7\"");
        assert_eq!(parse_etag("\"0\""), Some(0));
        assert_eq!(parse_etag("0"), Some(0));
        assert_eq!(parse_etag(" \"42\" "), Some(42));
        assert_eq!(parse_etag("42"), Some(42));
        assert_eq!(parse_etag("W/\"42\""), Some(42));
        assert_eq!(parse_etag("W/42"), Some(42));
        assert_eq!(parse_etag("123456789012"), Some(123_456_789_012));
        assert_eq!(parse_etag("1234567890123"), None);
        assert_eq!(parse_etag("w/\"42\""), None);
        assert_eq!(parse_etag("\"\""), None);
        assert_eq!(parse_etag("\"-1\""), None);
        assert_eq!(parse_etag("garbage"), None);

        // If-None-Match list, weak, wildcard, and quoted-comma handling
        assert_eq!(parse_if_none_match("*"), Some(IfNoneMatch::Any));
        assert_eq!(parse_if_none_match(" * "), Some(IfNoneMatch::Any));
        assert_eq!(parse_if_none_match("\"*\""), None);
        assert_eq!(parse_if_none_match("\"1\", W/\"2\", 3"), Some(IfNoneMatch::Versions(vec![1, 2, 3])));
        assert_eq!(parse_if_none_match("\"1,2\""), None);
        assert_eq!(parse_if_none_match("\"1,2\", W/\"4\""), Some(IfNoneMatch::Versions(vec![4])));
        assert_eq!(parse_if_none_match("garbage"), None);
    }

    #[tokio::test]
    async fn put_create_get_conditional_and_update_lifecycle() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();

        // Unknown sync -> 404 on get, delete, free_device, list_devices, remove_device
        assert!(matches!(
            get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, NOW, &locks).await,
            Err(VesperSyncError::NotFound)
        ));
        let blob1 = sample_blob(1, MIN_BLOB_BYTES);
        // PUT on unknown sync with non-zero If-Match -> 412 with current version 0 (never 404)
        assert!(matches!(
            put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 3, &blob1), NOW, &locks).await,
            Err(VesperSyncError::VersionMismatch { current_version: 0 })
        ));
        assert!(matches!(delete_sync(dir.path(), SYNC_ID, TOKEN, NOW, &locks).await, Err(VesperSyncError::NotFound)));
        assert!(matches!(
            free_device(dir.path(), SYNC_ID, TOKEN, DEVICE_A, NOW, &locks).await,
            Err(VesperSyncError::NotFound)
        ));
        assert!(matches!(
            list_devices(dir.path(), SYNC_ID, TOKEN, Some(DEVICE_A), NOW, &locks).await,
            Err(VesperSyncError::NotFound)
        ));
        assert!(matches!(
            remove_device(dir.path(), SYNC_ID, TOKEN, &device_hash_hex(DEVICE_A), NOW, &locks).await,
            Err(VesperSyncError::NotFound)
        ));

        // Create (If-Match: 0) without device header is allowed and records no device
        let created_no_dev =
            put(dir.path(), SYNC_ID, put_req(TOKEN, None, None, 0, &blob1), NOW, &locks).await.unwrap();
        assert_eq!(created_no_dev, VesperPutOutcome { version: 1, created: true });
        let initial_list = list_devices(dir.path(), SYNC_ID, TOKEN, None, NOW, &locks).await.unwrap();
        assert_eq!(initial_list.devices, Vec::new());

        // Duplicate create with right token -> 412 with current version 1
        assert!(matches!(
            put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_B), None, 0, &blob1), NOW + 1, &locks).await,
            Err(VesperSyncError::VersionMismatch { current_version: 1 })
        ));
        // Duplicate create with wrong token -> 403 WrongToken
        assert!(matches!(
            put(dir.path(), SYNC_ID, put_req(OTHER_TOKEN, Some(DEVICE_B), None, 0, &blob1), NOW + 1, &locks).await,
            Err(VesperSyncError::WrongToken)
        ));

        // GET -> 200 with blob and version 1; malformed label is ignored, never 400
        let fetched =
            get(dir.path(), SYNC_ID, Some(DEVICE_A), Some("bad label!"), None, NOW + 2, &locks).await.unwrap();
        assert_eq!(fetched, VesperGetOutcome::Found { version: 1, blob: blob1.clone() });
        let fetched_b = get(dir.path(), SYNC_ID, Some(DEVICE_B), Some(LABEL_B), None, NOW + 3, &locks).await.unwrap();
        assert_eq!(fetched_b, VesperGetOutcome::Found { version: 1, blob: blob1.clone() });

        // GET with matching If-None-Match -> 304; omits label so LABEL_B is kept
        let not_mod = get(dir.path(), SYNC_ID, Some(DEVICE_B), None, parse_if_none_match("\"1\""), NOW + 4, &locks)
            .await
            .unwrap();
        assert_eq!(not_mod, VesperGetOutcome::NotModified { version: 1 });

        // list_devices does not record caller, sorts by seen descending, and handles missing/malformed device_id
        let list_no_dev = list_devices(dir.path(), SYNC_ID, TOKEN, None, NOW + 5, &locks).await.unwrap();
        assert!(list_no_dev.devices.iter().all(|d| !d.you));
        let list_malformed_dev =
            list_devices(dir.path(), SYNC_ID, TOKEN, Some("invalid!"), NOW + 5, &locks).await.unwrap();
        assert!(list_malformed_dev.devices.iter().all(|d| !d.you));

        let list = list_devices(dir.path(), SYNC_ID, TOKEN, Some(DEVICE_A), NOW + 5, &locks).await.unwrap();
        assert_eq!(list.max, 0);
        assert_eq!(list.idle, DEVICE_IDLE_SECS);
        assert_eq!(list.now, NOW + 5);
        assert_eq!(list.devices.len(), 2);
        // DEVICE_B was seen at NOW + 3, DEVICE_A at NOW + 2
        assert_eq!(list.devices[0].id, device_hash_hex(DEVICE_B));
        assert_eq!(list.devices[0].label.as_deref(), Some(LABEL_B));
        assert!(!list.devices[0].you);
        assert_eq!(list.devices[0].seen, NOW + 3);
        assert_eq!(list.devices[1].id, device_hash_hex(DEVICE_A));
        assert_eq!(list.devices[1].label, None);
        assert!(list.devices[1].you);
        assert_eq!(list.devices[1].seen, NOW + 2);

        // Metadata never stores plaintext token or device id
        let sync_dir = dir.path().join(sync_dir_name(SYNC_ID));
        let meta_text = tokio::fs::read_to_string(sync_dir.join(META_FILE_NAME)).await.unwrap();
        assert!(!meta_text.contains(TOKEN));
        assert!(!meta_text.contains(DEVICE_A));
        assert!(!meta_text.contains(DEVICE_B));

        // Update at 4 MiB limit
        let blob2 = sample_blob(2, MAX_BLOB_BYTES);
        let updated =
            put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), Some(LABEL_A), 1, &blob2), NOW + 6, &locks)
                .await
                .unwrap();
        assert_eq!(updated, VesperPutOutcome { version: 2, created: false });
        assert!(!sync_dir.join("blob-1.bin").exists());
        assert!(sync_dir.join("blob-2.bin").exists());

        // Stale update -> 412 with current version 2
        assert!(matches!(
            put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 1, &blob1), NOW + 7, &locks).await,
            Err(VesperSyncError::VersionMismatch { current_version: 2 })
        ));
    }

    #[tokio::test]
    async fn wrong_token_is_checked_before_version_and_blocks_mutations() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob = sample_blob(9, 32);
        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob), NOW, &locks).await.unwrap();

        // Wrong token with stale version must return WrongToken (403), not VersionMismatch (412)
        assert!(matches!(
            put(dir.path(), SYNC_ID, put_req(OTHER_TOKEN, Some(DEVICE_A), None, 99, &blob), NOW + 1, &locks).await,
            Err(VesperSyncError::WrongToken)
        ));
        assert!(matches!(
            list_devices(dir.path(), SYNC_ID, OTHER_TOKEN, Some(DEVICE_A), NOW + 1, &locks).await,
            Err(VesperSyncError::WrongToken)
        ));
        assert!(matches!(
            free_device(dir.path(), SYNC_ID, OTHER_TOKEN, DEVICE_A, NOW + 1, &locks).await,
            Err(VesperSyncError::WrongToken)
        ));
        assert!(matches!(
            remove_device(dir.path(), SYNC_ID, OTHER_TOKEN, &device_hash_hex(DEVICE_A), NOW + 1, &locks).await,
            Err(VesperSyncError::WrongToken)
        ));
        assert!(matches!(
            delete_sync(dir.path(), SYNC_ID, OTHER_TOKEN, NOW + 1, &locks).await,
            Err(VesperSyncError::WrongToken)
        ));
    }

    #[derive(Clone)]
    struct CountingOps {
        writes: Arc<AtomicUsize>,
    }

    impl CountingOps {
        fn new() -> Self { Self { writes: Arc::new(AtomicUsize::new(0)) } }
        fn write_count(&self) -> usize { self.writes.load(Ordering::SeqCst) }
    }

    impl AtomicWriteOps for CountingOps {
        async fn write_temp(&self, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
            self.writes.fetch_add(1, Ordering::SeqCst);
            tokio::fs::write(tmp, content).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))
        }

        async fn rename(&self, tmp: &Path, final_path: &Path) -> Result<(), AtomicWriteError> {
            tokio::fs::rename(tmp, final_path).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::Rename, e))
        }
    }

    #[tokio::test]
    async fn get_touches_expiry_daily_and_device_seen_hourly_and_relabels_at_once() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob = sample_blob(5, 32);

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), Some(LABEL_A), 0, &blob), NOW, &locks).await.unwrap();

        // Within 1 day and without device header: 304 does not rewrite meta.json
        let ops = CountingOps::new();
        for elapsed in [1, 3600, SYNC_TOUCH_SECS] {
            let res = get_with_ops(
                dir.path(),
                SYNC_ID,
                GetParams { device_id: None, label: None, if_none_match: parse_if_none_match("\"1\"") },
                NOW + elapsed,
                &locks,
                ops.clone(),
            )
            .await
            .unwrap();
            assert_eq!(res, VesperGetOutcome::NotModified { version: 1 });
        }
        assert_eq!(ops.write_count(), 0);

        // At 1 day + 1s: 304 renews last_access once; subsequent GET within an hour does not write again
        let res = get_with_ops(
            dir.path(),
            SYNC_ID,
            GetParams { device_id: None, label: None, if_none_match: parse_if_none_match("\"1\"") },
            NOW + SYNC_TOUCH_SECS + 1,
            &locks,
            ops.clone(),
        )
        .await
        .unwrap();
        assert_eq!(res, VesperGetOutcome::NotModified { version: 1 });
        assert_eq!(ops.write_count(), 1);

        let res = get_with_ops(
            dir.path(),
            SYNC_ID,
            GetParams { device_id: None, label: None, if_none_match: None },
            NOW + SYNC_TOUCH_SECS + 1 + 3600,
            &locks,
            ops.clone(),
        )
        .await
        .unwrap();
        assert_eq!(res, VesperGetOutcome::Found { version: 1, blob });
        assert_eq!(ops.write_count(), 1);

        // Device seen is not rewritten before 1h unless relabeling, and updates at 1h
        let dev_ops = CountingOps::new();
        get_with_ops(
            dir.path(),
            SYNC_ID,
            GetParams { device_id: Some(DEVICE_A), label: Some(LABEL_A), if_none_match: parse_if_none_match("\"1\"") },
            NOW + 1800,
            &locks,
            dev_ops.clone(),
        )
        .await
        .unwrap();
        assert_eq!(dev_ops.write_count(), 0);

        // Changing label writes immediately even under 1h
        get_with_ops(
            dir.path(),
            SYNC_ID,
            GetParams { device_id: Some(DEVICE_A), label: Some(LABEL_B), if_none_match: parse_if_none_match("\"1\"") },
            NOW + 1801,
            &locks,
            dev_ops.clone(),
        )
        .await
        .unwrap();
        assert_eq!(dev_ops.write_count(), 1);
        let list = list_devices(dir.path(), SYNC_ID, TOKEN, None, NOW + 1802, &locks).await.unwrap();
        assert_eq!(list.devices[0].label.as_deref(), Some(LABEL_B));

        // After another hour with same label, seen is updated
        get_with_ops(
            dir.path(),
            SYNC_ID,
            GetParams { device_id: Some(DEVICE_A), label: Some(LABEL_B), if_none_match: parse_if_none_match("\"1\"") },
            NOW + 1801 + SYNC_DEVICE_TOUCH_SECS,
            &locks,
            dev_ops.clone(),
        )
        .await
        .unwrap();
        assert_eq!(dev_ops.write_count(), 2);
    }

    #[tokio::test]
    async fn free_device_remove_device_and_30_day_boundaries() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob = sample_blob(3, 40);
        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), Some(LABEL_A), 0, &blob), NOW, &locks).await.unwrap();
        get(dir.path(), SYNC_ID, Some(DEVICE_B), Some(LABEL_B), None, NOW + 10, &locks).await.unwrap();

        // Free device B: removes slot and label without adding to removed blocklist
        free_device(dir.path(), SYNC_ID, TOKEN, DEVICE_B, NOW + 20, &locks).await.unwrap();
        // Repeating free_device when device is not listed still succeeds (204)
        free_device(dir.path(), SYNC_ID, TOKEN, DEVICE_B, NOW + 21, &locks).await.unwrap();
        // Device B is not blocked and can GET again
        assert!(get(dir.path(), SYNC_ID, Some(DEVICE_B), None, None, NOW + 22, &locks).await.is_ok());

        // Remove device B: moves to removed blocklist for 30 days
        let slot_b = device_hash_hex(DEVICE_B);
        remove_device(dir.path(), SYNC_ID, TOKEN, &slot_b, NOW + 30, &locks).await.unwrap();
        // Removing an unlisted slot also succeeds and marks it gone
        let slot_c = device_hash_hex(DEVICE_C);
        remove_device(dir.path(), SYNC_ID, TOKEN, &slot_c, NOW + 30, &locks).await.unwrap();

        // Just before 30d boundary: still blocked at removed_at + 30d - 1s
        let still_blocked = NOW + 30 + REMOVED_DEVICE_BLOCK_SECS - 1;
        assert!(matches!(
            get(dir.path(), SYNC_ID, Some(DEVICE_B), None, None, still_blocked, &locks).await,
            Err(VesperSyncError::DeviceRemoved)
        ));
        assert!(matches!(
            put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_B), None, 1, &blob), still_blocked, &locks).await,
            Err(VesperSyncError::DeviceRemoved)
        ));
        assert!(matches!(
            get(dir.path(), SYNC_ID, Some(DEVICE_C), None, None, still_blocked, &locks).await,
            Err(VesperSyncError::DeviceRemoved)
        ));
        // list_devices is still allowed for a removed device (does not check gone or record caller)
        assert!(list_devices(dir.path(), SYNC_ID, TOKEN, Some(DEVICE_B), still_blocked, &locks).await.is_ok());

        // At exact 30d boundary (removed_at + 30d): block expires
        let block_expired = NOW + 30 + REMOVED_DEVICE_BLOCK_SECS;
        assert!(get(dir.path(), SYNC_ID, Some(DEVICE_B), None, None, block_expired, &locks).await.is_ok());
    }

    #[tokio::test]
    async fn device_idle_30_day_boundary_prunes_slot() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob = sample_blob(4, 32);

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob), NOW, &locks).await.unwrap();
        get(dir.path(), SYNC_ID, Some(DEVICE_B), Some(LABEL_B), None, NOW, &locks).await.unwrap();

        // At NOW + 30d + 1h - 1s: DEVICE_B is still present (touch throttle tolerance)
        let almost_idle = NOW + DEVICE_IDLE_SECS + SYNC_DEVICE_TOUCH_SECS - 1;
        let list_before = list_devices(dir.path(), SYNC_ID, TOKEN, Some(DEVICE_A), almost_idle, &locks).await.unwrap();
        assert_eq!(list_before.devices.len(), 2);

        // Refresh DEVICE_A only, then check at NOW + 30d + 1h exact: DEVICE_B is pruned
        get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, almost_idle, &locks).await.unwrap();
        let list_at_edge =
            list_devices(dir.path(), SYNC_ID, TOKEN, Some(DEVICE_A), almost_idle + 1, &locks).await.unwrap();
        assert_eq!(list_at_edge.devices.len(), 1);
        assert_eq!(list_at_edge.devices[0].id, device_hash_hex(DEVICE_A));
    }

    #[tokio::test]
    async fn sync_expiry_90_day_boundary_and_recreate() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob1 = sample_blob(5, 32);
        let blob2 = sample_blob(6, 32);
        let sync_dir = dir.path().join(sync_dir_name(SYNC_ID));

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob1), NOW, &locks).await.unwrap();

        // At NOW + 90d + 1d - 1s: still alive and daily touch updates last_access
        let last_alive_at = NOW + SYNC_RETENTION_SECS + SYNC_TOUCH_SECS - 1;
        let res = get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, last_alive_at, &locks).await;
        assert!(matches!(res, Ok(VesperGetOutcome::Found { version: 1, .. })));

        // At last_access + 90d + 1d exact: expired -> 404 and directory deleted
        let expired_at = last_alive_at + SYNC_RETENTION_SECS + SYNC_TOUCH_SECS;
        assert!(matches!(
            get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, expired_at, &locks).await,
            Err(VesperSyncError::NotFound)
        ));
        assert!(!sync_dir.exists());

        // Recreate on an expired sync (without prior GET) replaces it cleanly
        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob1), NOW, &locks).await.unwrap();
        let recreate_at = NOW + SYNC_RETENTION_SECS + SYNC_TOUCH_SECS;
        let recreated =
            put(dir.path(), SYNC_ID, put_req(OTHER_TOKEN, Some(DEVICE_B), None, 0, &blob2), recreate_at, &locks)
                .await
                .unwrap();
        assert_eq!(recreated, VesperPutOutcome { version: 1, created: true });
        let fetched = get(dir.path(), SYNC_ID, Some(DEVICE_B), None, None, recreate_at + 1, &locks).await.unwrap();
        assert_eq!(fetched, VesperGetOutcome::Found { version: 1, blob: blob2 });
    }

    #[tokio::test]
    async fn revoke_clears_devices_and_removed_expires_in_30_days_and_keeps_get_working() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob1 = sample_blob(7, 32);
        let revoke_blob = sample_blob(8, 64);

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), Some(LABEL_A), 0, &blob1), NOW, &locks).await.unwrap();
        get(dir.path(), SYNC_ID, Some(DEVICE_B), Some(LABEL_B), None, NOW + 1, &locks).await.unwrap();
        remove_device(dir.path(), SYNC_ID, TOKEN, &device_hash_hex(DEVICE_C), NOW + 1, &locks).await.unwrap();

        // Even a removed device can trigger revoke PUT (device check is skipped on revoke)
        let revoke_at = NOW + 2;
        let revoked = put(
            dir.path(),
            SYNC_ID,
            VesperPutRequest {
                token: TOKEN,
                device_id: Some(DEVICE_C),
                label: Some(LABEL_A),
                expected_version: 1,
                revoke: true,
                created_by: "alice",
                blob: &revoke_blob,
            },
            revoke_at,
            &locks,
        )
        .await
        .unwrap();
        assert_eq!(revoked, VesperPutOutcome { version: 2, created: false });

        // Meta has empty devices and removed, and revoked = true
        let sync_dir = dir.path().join(sync_dir_name(SYNC_ID));
        let meta_bytes = tokio::fs::read(sync_dir.join(META_FILE_NAME)).await.unwrap();
        let meta: VesperSyncMeta = serde_json::from_slice(&meta_bytes).unwrap();
        assert!(meta.revoked);
        assert_eq!(meta.devices, Vec::new());
        assert_eq!(meta.removed, Vec::new());

        // Subsequent PUT (both update and create with right token), list_devices, and remove_device return Revoked (410)
        assert!(matches!(
            put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 2, &blob1), revoke_at + 1, &locks).await,
            Err(VesperSyncError::Revoked)
        ));
        assert!(matches!(
            put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_B), None, 0, &blob1), revoke_at + 1, &locks).await,
            Err(VesperSyncError::Revoked)
        ));
        assert!(matches!(
            list_devices(dir.path(), SYNC_ID, TOKEN, Some(DEVICE_A), revoke_at + 1, &locks).await,
            Err(VesperSyncError::Revoked)
        ));
        assert!(matches!(
            remove_device(dir.path(), SYNC_ID, TOKEN, &device_hash_hex(DEVICE_A), revoke_at + 1, &locks).await,
            Err(VesperSyncError::Revoked)
        ));

        // free_device returns Ok(()) (no revoked check)
        free_device(dir.path(), SYNC_ID, TOKEN, DEVICE_A, revoke_at + 1, &locks).await.unwrap();

        // GET still returns the revoke blob even for previously removed DEVICE_C and does not renew expiry
        let almost_expired = revoke_at + SYNC_REVOKED_RETENTION_SECS - 1;
        let fetched = get(dir.path(), SYNC_ID, Some(DEVICE_C), None, None, almost_expired, &locks).await.unwrap();
        assert_eq!(fetched, VesperGetOutcome::Found { version: 2, blob: revoke_blob.clone() });
        let not_mod =
            get(dir.path(), SYNC_ID, Some(DEVICE_B), None, parse_if_none_match("\"2\""), almost_expired, &locks)
                .await
                .unwrap();
        assert_eq!(not_mod, VesperGetOutcome::NotModified { version: 2 });

        // Revoked marker expires after exactly 30 days (not 90 days, no daily touch tolerance)
        assert!(matches!(
            get(dir.path(), SYNC_ID, Some(DEVICE_B), None, None, almost_expired + 1, &locks).await,
            Err(VesperSyncError::NotFound)
        ));
        assert!(!sync_dir.exists());

        // DELETE /<id> works on an active revoked sync
        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob1), NOW, &locks).await.unwrap();
        put(
            dir.path(),
            SYNC_ID,
            VesperPutRequest {
                token: TOKEN,
                device_id: Some(DEVICE_A),
                label: None,
                expected_version: 1,
                revoke: true,
                created_by: "alice",
                blob: &revoke_blob,
            },
            NOW + 1,
            &locks,
        )
        .await
        .unwrap();
        delete_sync(dir.path(), SYNC_ID, TOKEN, NOW + 2, &locks).await.unwrap();
        assert!(!sync_dir.exists());
        assert!(matches!(
            get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, NOW + 3, &locks).await,
            Err(VesperSyncError::NotFound)
        ));
    }

    #[derive(Clone, Copy)]
    struct FailRenameByFileNameOps {
        fail_file_name: &'static str,
        error_kind: io::ErrorKind,
    }

    impl AtomicWriteOps for FailRenameByFileNameOps {
        async fn write_temp(&self, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
            tokio::fs::write(tmp, content).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))
        }

        async fn rename(&self, tmp: &Path, final_path: &Path) -> Result<(), AtomicWriteError> {
            if final_path.file_name().and_then(|n| n.to_str()) == Some(self.fail_file_name) {
                return Err(AtomicWriteError::new(
                    AtomicWriteStage::Rename,
                    io::Error::new(self.error_kind, "injected rename failure"),
                ));
            }
            tokio::fs::rename(tmp, final_path).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::Rename, e))
        }
    }

    #[tokio::test]
    async fn crash_safe_write_leaves_old_version_readable_and_maps_storage_full() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob1 = sample_blob(10, 48);
        let blob2 = sample_blob(11, 48);
        let sync_dir = dir.path().join(sync_dir_name(SYNC_ID));

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob1), NOW, &locks).await.unwrap();

        // Inject StorageFull on meta.json commit after blob-2.bin is written
        let ops = FailRenameByFileNameOps { fail_file_name: META_FILE_NAME, error_kind: io::ErrorKind::StorageFull };
        let res = put_with_ops(
            dir.path(),
            SYNC_ID,
            put_req(TOKEN, Some(DEVICE_A), None, 1, &blob2),
            NOW + 1,
            &locks,
            ops,
            MAX_TOTAL_BLOB_BYTES,
        )
        .await;
        assert!(matches!(res, Err(VesperSyncError::StorageFull)));

        // Version 1 remains readable and uncorrupted
        let fetched = get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, NOW + 2, &locks).await.unwrap();
        assert_eq!(fetched, VesperGetOutcome::Found { version: 1, blob: blob1.clone() });

        // Simulate a hard crash leaving an orphan blob-2.bin on disk before meta.json commit
        let orphan_blob = sync_dir.join("blob-2.bin");
        tokio::fs::write(&orphan_blob, &blob2).await.unwrap();
        let fetched_before_recovery =
            get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, NOW + 3, &locks).await.unwrap();
        assert_eq!(fetched_before_recovery, VesperGetOutcome::Found { version: 1, blob: blob1 });

        // Sweep cleans orphan blob without disturbing active version 1
        let stats = sweep_expired(dir.path(), NOW + 4, &locks).await.unwrap();
        assert_eq!(stats, VesperSweepStats { scanned: 1, removed_expired: 0, removed_orphan_blobs: 1 });
        assert!(!orphan_blob.exists());
        assert!(sync_dir.join("blob-1.bin").exists());
    }

    #[tokio::test]
    async fn concurrent_put_cas_allows_exactly_one_winner() {
        let dir = TempDir::new().unwrap();
        let locks = Arc::new(FileLockManager::new());
        let blob1 = sample_blob(1, 32);
        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob1), NOW, &locks).await.unwrap();

        let blob_a = Arc::new(sample_blob(20, 64));
        let blob_b = Arc::new(sample_blob(21, 64));

        let root_a = dir.path().to_path_buf();
        let locks_a = Arc::clone(&locks);
        let data_a = Arc::clone(&blob_a);
        let task_a = tokio::spawn(async move {
            put(&root_a, SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 1, &data_a), NOW + 1, &locks_a).await
        });

        let root_b = dir.path().to_path_buf();
        let locks_b = Arc::clone(&locks);
        let data_b = Arc::clone(&blob_b);
        let task_b = tokio::spawn(async move {
            put(&root_b, SYNC_ID, put_req(TOKEN, Some(DEVICE_B), None, 1, &data_b), NOW + 2, &locks_b).await
        });

        let (res_a, res_b) = tokio::join!(task_a, task_b);
        let res_a = res_a.unwrap();
        let res_b = res_b.unwrap();

        let expected_winner_blob = match (&res_a, &res_b) {
            (
                Ok(VesperPutOutcome { version: 2, created: false }),
                Err(VesperSyncError::VersionMismatch { current_version: 2 }),
            ) => blob_a.as_slice(),
            (
                Err(VesperSyncError::VersionMismatch { current_version: 2 }),
                Ok(VesperPutOutcome { version: 2, created: false }),
            ) => blob_b.as_slice(),
            other => panic!("expected exactly one CAS winner and one 412 mismatch, got {other:?}"),
        };

        let stored = get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, NOW + 3, &locks).await.unwrap();
        assert_eq!(stored, VesperGetOutcome::Found { version: 2, blob: expected_winner_blob.to_vec() });
    }

    #[tokio::test]
    async fn sweep_removes_expired_active_and_revoked_and_keeps_live_syncs() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let expired_id = "expired_sync_id_0123456789";
        let active_id = "active__sync_id_0123456789";
        let revoked_id = "revoked_sync_id_0123456789";
        let blob = sample_blob(12, 32);

        put(dir.path(), expired_id, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob), NOW, &locks).await.unwrap();
        put(dir.path(), active_id, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob), NOW + 100, &locks).await.unwrap();
        put(
            dir.path(),
            revoked_id,
            VesperPutRequest {
                token: TOKEN,
                device_id: Some(DEVICE_A),
                label: None,
                expected_version: 0,
                revoke: true,
                created_by: "alice",
                blob: &blob,
            },
            NOW,
            &locks,
        )
        .await
        .unwrap();

        // At exactly 30 days: revoked sync is swept, active syncs remain
        let stats_30d = sweep_expired(dir.path(), NOW + SYNC_REVOKED_RETENTION_SECS, &locks).await.unwrap();
        assert_eq!(stats_30d, VesperSweepStats { scanned: 3, removed_expired: 1, removed_orphan_blobs: 0 });
        assert!(!dir.path().join(sync_dir_name(revoked_id)).exists());
        assert!(dir.path().join(sync_dir_name(expired_id)).exists());
        assert!(dir.path().join(sync_dir_name(active_id)).exists());

        // At 90 days + daily touch tolerance: expired_id is swept, active_id (at NOW + 100) remains
        let stats_90d = sweep_expired(dir.path(), NOW + SYNC_RETENTION_SECS + SYNC_TOUCH_SECS, &locks).await.unwrap();
        assert_eq!(stats_90d, VesperSweepStats { scanned: 2, removed_expired: 1, removed_orphan_blobs: 0 });
        assert!(!dir.path().join(sync_dir_name(expired_id)).exists());
        assert!(dir.path().join(sync_dir_name(active_id)).exists());
    }

    #[tokio::test]
    async fn get_with_failing_meta_write_still_returns_found_and_not_modified() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob = sample_blob(13, 40);

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), Some(LABEL_A), 0, &blob), NOW, &locks).await.unwrap();

        let failing_ops =
            FailRenameByFileNameOps { fail_file_name: META_FILE_NAME, error_kind: io::ErrorKind::PermissionDenied };
        let touch_at = NOW + SYNC_TOUCH_SECS + 1;

        // Meta write fails on both device registration and last_access touch, yet Found and NotModified still succeed.
        let found = get_with_ops(
            dir.path(),
            SYNC_ID,
            GetParams { device_id: Some(DEVICE_B), label: Some(LABEL_B), if_none_match: None },
            touch_at,
            &locks,
            failing_ops,
        )
        .await
        .unwrap();
        assert_eq!(found, VesperGetOutcome::Found { version: 1, blob });

        let not_mod = get_with_ops(
            dir.path(),
            SYNC_ID,
            GetParams { device_id: Some(DEVICE_B), label: Some(LABEL_B), if_none_match: parse_if_none_match("\"1\"") },
            touch_at,
            &locks,
            failing_ops,
        )
        .await
        .unwrap();
        assert_eq!(not_mod, VesperGetOutcome::NotModified { version: 1 });

        // Device-removed refusals still return errors even when meta writes fail.
        remove_device(dir.path(), SYNC_ID, TOKEN, &device_hash_hex(DEVICE_B), touch_at + 1, &locks).await.unwrap();
        assert!(matches!(
            get_with_ops(
                dir.path(),
                SYNC_ID,
                GetParams { device_id: Some(DEVICE_B), label: None, if_none_match: None },
                touch_at + 2,
                &locks,
                failing_ops,
            )
            .await,
            Err(VesperSyncError::DeviceRemoved)
        ));
    }

    #[tokio::test]
    async fn sweep_continues_past_broken_sync_dir_and_removes_other_expired_sync() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let expired_id = "expired_sync_id_0123456789";
        let broken_dir_meta_id = "broken_dir_meta_0123456789";
        let unreadable_meta_id = "unreadable_meta_0123456789";
        let blob = sample_blob(14, 32);

        put(dir.path(), expired_id, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob), NOW, &locks).await.unwrap();

        // Broken dir 1: meta.json is a directory instead of a file.
        let broken_dir = dir.path().join(broken_dir_meta_id);
        tokio::fs::create_dir_all(broken_dir.join(META_FILE_NAME)).await.unwrap();

        // Broken dir 2: live sync whose meta.json cannot be read (permission 000 on unix).
        let sweep_at = NOW + SYNC_RETENTION_SECS + SYNC_TOUCH_SECS;
        put(dir.path(), unreadable_meta_id, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob), sweep_at, &locks)
            .await
            .unwrap();
        #[cfg(unix)]
        let unreadable_meta_path = dir.path().join(sync_dir_name(unreadable_meta_id)).join(META_FILE_NAME);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            tokio::fs::set_permissions(&unreadable_meta_path, std::fs::Permissions::from_mode(0o000)).await.unwrap();
        }

        let stats = sweep_expired(dir.path(), sweep_at, &locks).await.unwrap();

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = tokio::fs::set_permissions(&unreadable_meta_path, std::fs::Permissions::from_mode(0o644)).await;
        }

        assert_eq!(stats.removed_expired, 1);
        assert!(!dir.path().join(sync_dir_name(expired_id)).exists());
        assert!(broken_dir.exists());
        assert!(dir.path().join(sync_dir_name(unreadable_meta_id)).exists());
    }

    #[tokio::test]
    async fn put_revoke_skips_device_validation_and_non_revoke_checks_token_before_device() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob1 = sample_blob(15, 32);
        let blob2 = sample_blob(16, 32);

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob1), NOW, &locks).await.unwrap();

        // Non-revoke PUT: token (403) -> version (412) -> device (400).
        assert!(matches!(
            put(dir.path(), SYNC_ID, put_req(OTHER_TOKEN, Some("bad!"), None, 1, &blob2), NOW + 1, &locks).await,
            Err(VesperSyncError::WrongToken)
        ));
        assert!(matches!(
            put(dir.path(), SYNC_ID, put_req(TOKEN, Some("bad!"), None, 99, &blob2), NOW + 1, &locks).await,
            Err(VesperSyncError::VersionMismatch { current_version: 1 })
        ));
        assert!(matches!(
            put(dir.path(), SYNC_ID, put_req(TOKEN, Some("bad!"), None, 1, &blob2), NOW + 1, &locks).await,
            Err(VesperSyncError::InvalidInput("device_id"))
        ));

        // Revoke PUT ignores malformed device_id on update and on create.
        let revoked_update = put(
            dir.path(),
            SYNC_ID,
            VesperPutRequest {
                token: TOKEN,
                device_id: Some("bad!"),
                label: None,
                expected_version: 1,
                revoke: true,
                created_by: "alice",
                blob: &blob2,
            },
            NOW + 2,
            &locks,
        )
        .await
        .unwrap();
        assert_eq!(revoked_update, VesperPutOutcome { version: 2, created: false });

        let other_sync_id = "other_sync_id_0123456789ab";
        let revoked_create = put(
            dir.path(),
            other_sync_id,
            VesperPutRequest {
                token: TOKEN,
                device_id: Some("bad!"),
                label: None,
                expected_version: 0,
                revoke: true,
                created_by: "alice",
                blob: &blob2,
            },
            NOW + 3,
            &locks,
        )
        .await
        .unwrap();
        assert_eq!(revoked_create, VesperPutOutcome { version: 1, created: true });
    }

    #[derive(Clone)]
    struct NotifyRenameOps {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        armed: Arc<std::sync::atomic::AtomicBool>,
    }

    impl NotifyRenameOps {
        fn new(started: Arc<tokio::sync::Notify>, release: Arc<tokio::sync::Notify>) -> Self {
            Self { started, release, armed: Arc::new(std::sync::atomic::AtomicBool::new(true)) }
        }
    }

    impl AtomicWriteOps for NotifyRenameOps {
        async fn write_temp(&self, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
            tokio::fs::write(tmp, content).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))
        }

        async fn rename(&self, tmp: &Path, final_path: &Path) -> Result<(), AtomicWriteError> {
            if self.armed.swap(false, Ordering::SeqCst) {
                let started = Arc::clone(&self.started);
                let release = Arc::clone(&self.release);
                let tmp = tmp.to_path_buf();
                let final_path = final_path.to_path_buf();
                let handle = tokio::spawn(async move {
                    started.notify_one();
                    release.notified().await;
                    tokio::fs::rename(&tmp, &final_path).await
                });
                return handle
                    .await
                    .map_err(|e| AtomicWriteError::new(AtomicWriteStage::Rename, io::Error::other(e)))?
                    .map_err(|e| AtomicWriteError::new(AtomicWriteStage::Rename, e));
            }
            tokio::fs::rename(tmp, final_path).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::Rename, e))
        }
    }

    #[tokio::test]
    async fn cancelled_put_holds_lock_until_write_completes() {
        let dir = TempDir::new().unwrap();
        let locks = Arc::new(FileLockManager::new());
        let blob0 = sample_blob(0x01, 32);
        let blob1 = sample_blob(0x11, 40);
        let blob2 = sample_blob(0x22, 40);

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob0), NOW, &locks).await.unwrap();

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let blocking_ops = NotifyRenameOps::new(Arc::clone(&started), Arc::clone(&release));

        {
            let mut put1 = Box::pin(put_with_ops(
                dir.path(),
                SYNC_ID,
                put_req(TOKEN, Some(DEVICE_A), None, 1, &blob1),
                NOW + 1,
                &locks,
                blocking_ops,
                MAX_TOTAL_BLOB_BYTES,
            ));
            tokio::select! {
                _ = &mut put1 => panic!("first PUT should have blocked on notify"),
                res = tokio::time::timeout(std::time::Duration::from_secs(2), started.notified()) => {
                    res.expect("timed out waiting for first PUT rename");
                }
            }
            // Drop first PUT caller future while its rename is in flight.
        }

        // Start a second PUT for the same expected_version; it must block until the first PUT's guard is released.
        let dir_path = dir.path().to_path_buf();
        let locks2 = Arc::clone(&locks);
        let blob2_copy = blob2.clone();
        let mut put2_handle = tokio::spawn(async move {
            put(&dir_path, SYNC_ID, put_req(TOKEN, Some(DEVICE_B), None, 1, &blob2_copy), NOW + 2, &locks2).await
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut put2_handle).await.is_err(),
            "second PUT must wait for cancelled first PUT's write lock"
        );

        release.notify_one();
        let put2_res = tokio::time::timeout(std::time::Duration::from_secs(2), put2_handle)
            .await
            .expect("second PUT timed out after release")
            .unwrap();
        assert!(matches!(put2_res, Err(VesperSyncError::VersionMismatch { current_version: 2 })));

        let stored = get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, NOW + 3, &locks).await.unwrap();
        assert_eq!(stored, VesperGetOutcome::Found { version: 2, blob: blob1 });
    }

    #[tokio::test]
    async fn cancelled_get_holds_lock_until_meta_write_completes() {
        let dir = TempDir::new().unwrap();
        let locks = Arc::new(FileLockManager::new());
        let blob1 = sample_blob(0x01, 32);
        let blob2 = sample_blob(0x02, 32);

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob1), NOW, &locks).await.unwrap();

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let blocking_ops = NotifyRenameOps::new(Arc::clone(&started), Arc::clone(&release));

        {
            let mut get1 = Box::pin(get_with_ops(
                dir.path(),
                SYNC_ID,
                GetParams { device_id: Some(DEVICE_B), label: None, if_none_match: Some(IfNoneMatch::Any) },
                NOW + 1,
                &locks,
                blocking_ops,
            ));
            tokio::select! {
                _ = &mut get1 => panic!("GET should have blocked on meta rename"),
                res = tokio::time::timeout(std::time::Duration::from_secs(2), started.notified()) => {
                    res.expect("timed out waiting for GET meta rename");
                }
            }
        }

        // A concurrent PUT must wait until the cancelled GET finishes writing meta.json, so version 2 is not overwritten.
        let dir_path = dir.path().to_path_buf();
        let locks2 = Arc::clone(&locks);
        let blob2_copy = blob2.clone();
        let mut put2_handle = tokio::spawn(async move {
            put(&dir_path, SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 1, &blob2_copy), NOW + 2, &locks2).await
        });
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut put2_handle).await.is_err(),
            "PUT must wait for cancelled GET's meta write"
        );

        release.notify_one();
        let put2_res = tokio::time::timeout(std::time::Duration::from_secs(2), put2_handle)
            .await
            .expect("PUT timed out after release")
            .unwrap()
            .unwrap();
        assert_eq!(put2_res, VesperPutOutcome { version: 2, created: false });
        assert_eq!(
            get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, NOW + 3, &locks).await.unwrap(),
            VesperGetOutcome::Found { version: 2, blob: blob2 }
        );
    }

    #[derive(Clone, Copy)]
    struct FailMetaSyncParentOps;

    impl AtomicWriteOps for FailMetaSyncParentOps {
        async fn write_temp(&self, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
            tokio::fs::write(tmp, content).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))
        }

        async fn rename(&self, tmp: &Path, final_path: &Path) -> Result<(), AtomicWriteError> {
            tokio::fs::rename(tmp, final_path).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::Rename, e))
        }

        async fn sync_parent(&self, parent: &Path) -> Result<(), AtomicWriteError> {
            if let Ok(bytes) = tokio::fs::read(parent.join(META_FILE_NAME)).await {
                if let Ok(meta) = serde_json::from_slice::<VesperSyncMeta>(&bytes) {
                    if meta.version == 2 {
                        return Err(AtomicWriteError::new(
                            AtomicWriteStage::SyncParent,
                            io::Error::other("injected meta sync_parent failure"),
                        ));
                    }
                }
            }
            Ok(())
        }
    }

    #[tokio::test]
    async fn meta_sync_parent_failure_does_not_remove_committed_new_blob() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob1 = sample_blob(0x31, 32);
        let blob2 = sample_blob(0x32, 48);

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob1), NOW, &locks).await.unwrap();

        let res = put_with_ops(
            dir.path(),
            SYNC_ID,
            put_req(TOKEN, Some(DEVICE_A), None, 1, &blob2),
            NOW + 1,
            &locks,
            FailMetaSyncParentOps,
            MAX_TOTAL_BLOB_BYTES,
        )
        .await;
        assert!(matches!(res, Err(VesperSyncError::Io(_))));

        // Since meta.json already points to version 2, blob-2.bin must remain intact and readable.
        let fetched = get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, NOW + 2, &locks).await.unwrap();
        assert_eq!(fetched, VesperGetOutcome::Found { version: 2, blob: blob2 });
    }

    #[tokio::test]
    async fn sync_ids_differing_only_in_case_are_independent() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let upper_id = "CaseSyncId_0123456789_AbCd";
        let lower_id = "casesyncid_0123456789_abcd";
        let blob_upper = sample_blob(0x41, 32);
        let blob_lower = sample_blob(0x42, 40);

        put(dir.path(), upper_id, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob_upper), NOW, &locks).await.unwrap();
        put(dir.path(), lower_id, put_req(OTHER_TOKEN, Some(DEVICE_B), None, 0, &blob_lower), NOW + 1, &locks)
            .await
            .unwrap();

        assert!(dir.path().join(sha256_hex(upper_id.as_bytes())).join(META_FILE_NAME).exists());
        assert!(dir.path().join(sha256_hex(lower_id.as_bytes())).join(META_FILE_NAME).exists());
        assert!(!dir.path().join(upper_id).exists());
        assert!(!dir.path().join(lower_id).exists());

        assert_eq!(
            get(dir.path(), upper_id, Some(DEVICE_A), None, None, NOW + 2, &locks).await.unwrap(),
            VesperGetOutcome::Found { version: 1, blob: blob_upper }
        );
        assert_eq!(
            get(dir.path(), lower_id, Some(DEVICE_B), None, None, NOW + 2, &locks).await.unwrap(),
            VesperGetOutcome::Found { version: 1, blob: blob_lower }
        );
    }

    #[tokio::test]
    async fn sync_expiry_and_device_idle_include_touch_tolerances() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob = sample_blob(0x51, 32);

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob), NOW, &locks).await.unwrap();
        get(dir.path(), SYNC_ID, Some(DEVICE_B), None, None, NOW, &locks).await.unwrap();

        // Device B is still alive at DEVICE_IDLE_SECS because SYNC_DEVICE_TOUCH_SECS tolerance applies.
        let list_at_idle =
            list_devices(dir.path(), SYNC_ID, TOKEN, Some(DEVICE_A), NOW + DEVICE_IDLE_SECS, &locks).await.unwrap();
        assert_eq!(list_at_idle.idle, DEVICE_IDLE_SECS);
        assert_eq!(list_at_idle.devices.len(), 2);

        // Sync is still alive at SYNC_RETENTION_SECS because SYNC_TOUCH_SECS tolerance applies.
        assert!(matches!(
            get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, NOW + SYNC_RETENTION_SECS, &locks).await,
            Ok(VesperGetOutcome::Found { version: 1, .. })
        ));
    }

    #[tokio::test]
    async fn storage_budget_caps_growth_and_allows_non_growing_writes_and_deletes() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let other_id = "budget_other_sync_01234567";
        let cap = 100u64;

        let blob_60 = sample_blob(0x60, 60);
        let blob_50 = sample_blob(0x50, 50);
        let blob_40 = sample_blob(0x40, 40);
        let blob_60_b = sample_blob(0x61, 60);
        let blob_revoke = sample_blob(0x62, 30);

        // First sync takes 60 bytes (total = 60 <= 100).
        put_with_ops(
            dir.path(),
            SYNC_ID,
            put_req(TOKEN, Some(DEVICE_A), None, 0, &blob_60),
            NOW,
            &locks,
            VesperAtomicWriteOps,
            cap,
        )
        .await
        .unwrap();

        // Second sync of 50 bytes would push total to 110 > 100 -> StorageFull (507).
        let over = put_with_ops(
            dir.path(),
            other_id,
            put_req(TOKEN, Some(DEVICE_B), None, 0, &blob_50),
            NOW + 1,
            &locks,
            VesperAtomicWriteOps,
            cap,
        )
        .await;
        assert!(matches!(over, Err(VesperSyncError::StorageFull)));

        // Second sync of 40 bytes fits (60 + 40 = 100 <= 100).
        put_with_ops(
            dir.path(),
            other_id,
            put_req(TOKEN, Some(DEVICE_B), None, 0, &blob_40),
            NOW + 2,
            &locks,
            VesperAtomicWriteOps,
            cap,
        )
        .await
        .unwrap();

        // Same-size update on first sync (100 - 60 + 60 = 100) stays allowed.
        put_with_ops(
            dir.path(),
            SYNC_ID,
            put_req(TOKEN, Some(DEVICE_A), None, 1, &blob_60_b),
            NOW + 3,
            &locks,
            VesperAtomicWriteOps,
            cap,
        )
        .await
        .unwrap();

        // Growing update on first sync (100 - 60 + 61 > 100) -> StorageFull.
        let blob_61 = sample_blob(0x63, 61);
        let grow_over = put_with_ops(
            dir.path(),
            SYNC_ID,
            put_req(TOKEN, Some(DEVICE_A), None, 2, &blob_61),
            NOW + 4,
            &locks,
            VesperAtomicWriteOps,
            cap,
        )
        .await;
        assert!(matches!(grow_over, Err(VesperSyncError::StorageFull)));

        // Smaller revoke marker (30 <= 60) stays allowed and drops total to 70.
        put_with_ops(
            dir.path(),
            SYNC_ID,
            VesperPutRequest {
                token: TOKEN,
                device_id: Some(DEVICE_A),
                label: None,
                expected_version: 2,
                revoke: true,
                created_by: "alice",
                blob: &blob_revoke,
            },
            NOW + 5,
            &locks,
            VesperAtomicWriteOps,
            cap,
        )
        .await
        .unwrap();

        // Deletes always stay allowed and free budget.
        delete_sync(dir.path(), SYNC_ID, TOKEN, NOW + 6, &locks).await.unwrap();
        put_with_ops(
            dir.path(),
            other_id,
            put_req(TOKEN, Some(DEVICE_B), None, 1, &blob_60),
            NOW + 7,
            &locks,
            VesperAtomicWriteOps,
            cap,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn revoked_sync_expires_at_exact_30_days_without_touch_tolerance() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob1 = sample_blob(0x71, 32);
        let revoke_blob = sample_blob(0x72, 40);
        let sync_dir = dir.path().join(sync_dir_name(SYNC_ID));

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob1), NOW, &locks).await.unwrap();
        let revoke_at = NOW + 5;
        put(
            dir.path(),
            SYNC_ID,
            VesperPutRequest {
                token: TOKEN,
                device_id: None,
                label: None,
                expected_version: 1,
                revoke: true,
                created_by: "alice",
                blob: &revoke_blob,
            },
            revoke_at,
            &locks,
        )
        .await
        .unwrap();

        // At 30 days - 1s: still readable.
        let before_expiry = revoke_at + SYNC_REVOKED_RETENTION_SECS - 1;
        assert_eq!(
            get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, before_expiry, &locks).await.unwrap(),
            VesperGetOutcome::Found { version: 2, blob: revoke_blob }
        );

        // At exactly 30 days: expired (no SYNC_TOUCH_SECS allowance for revoked syncs).
        let exact_expiry = revoke_at + SYNC_REVOKED_RETENTION_SECS;
        assert!(matches!(
            get(dir.path(), SYNC_ID, Some(DEVICE_A), None, None, exact_expiry, &locks).await,
            Err(VesperSyncError::NotFound)
        ));
        assert!(!sync_dir.exists());
    }

    #[derive(Clone)]
    struct RecordingSyncParentOps {
        synced_parents: Arc<std::sync::Mutex<Vec<PathBuf>>>,
        fail_on: Option<PathBuf>,
    }

    impl RecordingSyncParentOps {
        fn new(fail_on: Option<PathBuf>) -> Self {
            Self { synced_parents: Arc::new(std::sync::Mutex::new(Vec::new())), fail_on }
        }

        fn recorded(&self) -> Vec<PathBuf> { self.synced_parents.lock().unwrap().clone() }
    }

    impl AtomicWriteOps for RecordingSyncParentOps {
        async fn write_temp(&self, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
            tokio::fs::write(tmp, content).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))
        }

        async fn rename(&self, tmp: &Path, final_path: &Path) -> Result<(), AtomicWriteError> {
            tokio::fs::rename(tmp, final_path).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::Rename, e))
        }

        fn sync_parent(&self, parent: &Path) -> impl std::future::Future<Output = Result<(), AtomicWriteError>> + Send {
            self.synced_parents.lock().unwrap().push(parent.to_path_buf());
            if self.fail_on.as_deref() == Some(parent) {
                return std::future::ready(Err(AtomicWriteError::new(
                    AtomicWriteStage::SyncParent,
                    io::Error::other("injected dir sync_parent failure"),
                )));
            }
            std::future::ready(Ok(()))
        }
    }

    #[tokio::test]
    async fn put_fsyncs_newly_created_root_and_sync_dir_parents_and_propagates_failure() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let root_dir = dir.path().join("sync");
        let other_id = "other_durable_sync_0123456";
        let blob = sample_blob(0x81, 32);

        // First create: both root_dir and sync_dir are new, so storage dir and root_dir must be fsynced.
        let ops1 = RecordingSyncParentOps::new(None);
        put_with_ops(
            &root_dir,
            SYNC_ID,
            put_req(TOKEN, Some(DEVICE_A), None, 0, &blob),
            NOW,
            &locks,
            ops1.clone(),
            MAX_TOTAL_BLOB_BYTES,
        )
        .await
        .unwrap();
        let sync_dir = root_dir.join(sync_dir_name(SYNC_ID));
        let recorded1 = ops1.recorded();
        assert!(recorded1.contains(&dir.path().to_path_buf()), "expected storage dir fsync, got {recorded1:?}");
        assert!(recorded1.contains(&root_dir), "expected sync root fsync, got {recorded1:?}");
        assert!(recorded1.contains(&sync_dir), "expected sync dir fsync, got {recorded1:?}");

        // Second PUT on existing sync: neither storage dir nor sync root is newly created.
        let ops2 = RecordingSyncParentOps::new(None);
        put_with_ops(
            &root_dir,
            SYNC_ID,
            put_req(TOKEN, Some(DEVICE_A), None, 1, &blob),
            NOW + 1,
            &locks,
            ops2.clone(),
            MAX_TOTAL_BLOB_BYTES,
        )
        .await
        .unwrap();
        let recorded2 = ops2.recorded();
        assert!(!recorded2.contains(&dir.path().to_path_buf()));
        assert!(!recorded2.contains(&root_dir));

        // Create second sync under existing root_dir: root_dir is fsynced, storage dir is not.
        let ops3 = RecordingSyncParentOps::new(None);
        put_with_ops(
            &root_dir,
            other_id,
            put_req(TOKEN, Some(DEVICE_A), None, 0, &blob),
            NOW + 2,
            &locks,
            ops3.clone(),
            MAX_TOTAL_BLOB_BYTES,
        )
        .await
        .unwrap();
        let recorded3 = ops3.recorded();
        assert!(!recorded3.contains(&dir.path().to_path_buf()));
        assert!(recorded3.contains(&root_dir));

        // Failure on storage dir fsync fails before meta commit.
        let fail_storage = TempDir::new().unwrap();
        let fail_root = fail_storage.path().join("sync");
        let ops_fail_storage = RecordingSyncParentOps::new(Some(fail_storage.path().to_path_buf()));
        let res_storage = put_with_ops(
            &fail_root,
            SYNC_ID,
            put_req(TOKEN, Some(DEVICE_A), None, 0, &blob),
            NOW,
            &locks,
            ops_fail_storage,
            MAX_TOTAL_BLOB_BYTES,
        )
        .await;
        assert!(matches!(res_storage, Err(VesperSyncError::Io(_))));
        assert!(!fail_root.join(sync_dir_name(SYNC_ID)).join(META_FILE_NAME).exists());

        // Failure on sync root fsync fails before meta commit and cleans up new sync_dir.
        let fail_root_dir = dir.path().join("sync_fail_root");
        let ops_fail_root = RecordingSyncParentOps::new(Some(fail_root_dir.clone()));
        let res_root = put_with_ops(
            &fail_root_dir,
            SYNC_ID,
            put_req(TOKEN, Some(DEVICE_A), None, 0, &blob),
            NOW,
            &locks,
            ops_fail_root,
            MAX_TOTAL_BLOB_BYTES,
        )
        .await;
        assert!(matches!(res_root, Err(VesperSyncError::Io(_))));
        assert!(!fail_root_dir.join(sync_dir_name(SYNC_ID)).exists());
    }

    #[derive(Clone)]
    struct NotifyWriteTempOps {
        started: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        armed: Arc<std::sync::atomic::AtomicBool>,
    }

    impl NotifyWriteTempOps {
        fn new(started: Arc<tokio::sync::Notify>, release: Arc<tokio::sync::Notify>) -> Self {
            Self { started, release, armed: Arc::new(std::sync::atomic::AtomicBool::new(true)) }
        }
    }

    impl AtomicWriteOps for NotifyWriteTempOps {
        async fn write_temp(&self, tmp: &Path, content: &[u8]) -> Result<(), AtomicWriteError> {
            if self.armed.swap(false, Ordering::SeqCst) {
                self.started.notify_one();
                self.release.notified().await;
            }
            tokio::fs::write(tmp, content).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::WriteTemp, e))
        }

        async fn rename(&self, tmp: &Path, final_path: &Path) -> Result<(), AtomicWriteError> {
            tokio::fs::rename(tmp, final_path).await.map_err(|e| AtomicWriteError::new(AtomicWriteStage::Rename, e))
        }
    }

    #[tokio::test]
    async fn concurrent_growing_creates_serialize_budget_check_and_reject_overflow() {
        let dir = TempDir::new().unwrap();
        let locks = Arc::new(FileLockManager::new());
        let cap = 100u64;
        let id_existing = "budget_exist_sync_01234567";
        let id_a = "budget_create_a_0123456789";
        let id_b = "budget_create_b_0123456789";

        let blob_60 = sample_blob(0x90, 60);
        let blob_30_a = sample_blob(0x91, 30);
        let blob_30_b = sample_blob(0x92, 30);

        put_with_ops(
            dir.path(),
            id_existing,
            put_req(TOKEN, Some(DEVICE_A), None, 0, &blob_60),
            NOW,
            &locks,
            VesperAtomicWriteOps,
            cap,
        )
        .await
        .unwrap();

        let started = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let ops_a = NotifyWriteTempOps::new(Arc::clone(&started), Arc::clone(&release));

        let root_a = dir.path().to_path_buf();
        let locks_a = Arc::clone(&locks);
        let task_a = tokio::spawn(async move {
            put_with_ops(
                &root_a,
                id_a,
                put_req(TOKEN, Some(DEVICE_A), None, 0, &blob_30_a),
                NOW + 1,
                &locks_a,
                ops_a,
                cap,
            )
            .await
        });

        tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
            .await
            .expect("task_a should reach write_temp");

        // Concurrent growing create for a different id must wait on the budget lock and then see 90 + 30 > 100 -> 507.
        let root_b = dir.path().to_path_buf();
        let locks_b = Arc::clone(&locks);
        let mut task_b = tokio::spawn(async move {
            put_with_ops(
                &root_b,
                id_b,
                put_req(TOKEN, Some(DEVICE_B), None, 0, &blob_30_b),
                NOW + 1,
                &locks_b,
                VesperAtomicWriteOps,
                cap,
            )
            .await
        });

        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(50), &mut task_b).await.is_err(),
            "concurrent growing create must wait for budget lock"
        );

        // Non-growing write on existing sync does NOT take the budget lock and completes immediately.
        let shrink_res = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            put_with_ops(
                dir.path(),
                id_existing,
                put_req(TOKEN, Some(DEVICE_A), None, 1, &blob_60),
                NOW + 2,
                &locks,
                VesperAtomicWriteOps,
                cap,
            ),
        )
        .await
        .expect("non-growing write must not wait for budget lock");
        assert!(shrink_res.is_ok());

        release.notify_one();
        let res_a = tokio::time::timeout(std::time::Duration::from_secs(2), task_a).await.unwrap().unwrap();
        let res_b = tokio::time::timeout(std::time::Duration::from_secs(2), task_b).await.unwrap().unwrap();
        assert_eq!(res_a.unwrap(), VesperPutOutcome { version: 1, created: true });
        assert!(matches!(res_b, Err(VesperSyncError::StorageFull)));
    }

    #[tokio::test]
    async fn put_samples_clock_under_per_sync_lock_after_waiting() {
        let dir = TempDir::new().unwrap();
        let locks = Arc::new(FileLockManager::new());
        let blob = sample_blob(0x95, 32);

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob), NOW, &locks).await.unwrap();

        let (sync_dir, meta_path) = sync_paths(dir.path(), SYNC_ID);
        let guard = locks.write_lock(&meta_path).await;

        let clock_val = Arc::new(std::sync::atomic::AtomicI64::new(NOW + 1));
        let clock_handle = Arc::clone(&clock_val);
        let clock = VesperSyncClock::custom(move || clock_handle.load(Ordering::SeqCst));

        let root = dir.path().to_path_buf();
        let locks_clone = Arc::clone(&locks);
        let blob_clone = blob.clone();
        let mut waiting_put = tokio::spawn(async move {
            super::put(&root, SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 1, &blob_clone), &clock, &locks_clone).await
        });

        assert!(tokio::time::timeout(std::time::Duration::from_millis(30), &mut waiting_put).await.is_err());

        // Advance the clock past expiry before releasing the lock.
        clock_val.store(NOW + SYNC_RETENTION_SECS + SYNC_TOUCH_SECS, Ordering::SeqCst);
        drop(guard);

        let res = tokio::time::timeout(std::time::Duration::from_secs(2), waiting_put)
            .await
            .expect("put should finish after lock release")
            .unwrap();
        assert!(matches!(res, Err(VesperSyncError::VersionMismatch { current_version: 0 })));
        assert!(!sync_dir.exists());
    }

    #[tokio::test]
    async fn sweep_skips_orphan_cleanup_when_sync_dir_fsync_fails() {
        let dir = TempDir::new().unwrap();
        let locks = FileLockManager::new();
        let blob = sample_blob(0x96, 32);

        put(dir.path(), SYNC_ID, put_req(TOKEN, Some(DEVICE_A), None, 0, &blob), NOW, &locks).await.unwrap();
        let sync_dir = dir.path().join(sync_dir_name(SYNC_ID));
        let orphan_blob = sync_dir.join("blob-2.bin");
        tokio::fs::write(&orphan_blob, &blob).await.unwrap();

        let ops = RecordingSyncParentOps::new(Some(sync_dir.clone()));
        let stats =
            sweep_expired_with_ops(dir.path(), &VesperSyncClock::fixed(NOW + 10), &locks, ops.clone()).await.unwrap();

        assert_eq!(stats, VesperSweepStats { scanned: 1, removed_expired: 0, removed_orphan_blobs: 0 });
        assert!(ops.recorded().contains(&sync_dir));
        assert!(orphan_blob.exists());
        assert!(sync_dir.join("blob-1.bin").exists());
    }
}
