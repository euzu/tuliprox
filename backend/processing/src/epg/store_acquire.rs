//! Fetching one EPG source into its parse-once store.
//!
//! A source is refreshed when its own cache TTL has passed (independent of the input's playlist TTL), when the
//! configured retention window changed, or when the request policy bypasses the cache. A fresh download is parsed
//! into a candidate store and checked against the source's quality gate before it replaces the last known good
//! store; a failed or rejected attempt keeps serving the previous store and is not retried before its cooldown.

use super::{epg_download_key, epg_download_limit, epg_source_label, link_or_copy_epg_file};
use crate::{
    metadata_sink::MetadataUpdateSink,
    parser::xmltv::{build_epg_store_candidate, EpgIngestDocument, EpgIngestWindow},
    processor::PlaylistProcessingContext,
};
use log::{debug, info, warn};
use shared::{
    error::TuliproxError,
    model::{EpgQualityRejection, EpgStoreStatus, EventSink, InputRefreshPolicy, PluginHost},
    utils::sanitize_sensitive_info,
};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_core::{
    model::{ConfigInput, EpgSource, EpgSourceOrigin, EpgSourceType},
    utils::request,
};
/// Serialises acquisitions of one store across runs (`FileLockManager` path inside the store directory).
const EPG_STORE_ACQUIRE_LOCK: &str = ".acquire.lock";

use tuliprox_repository::epg_store::{
    evaluate_epg_quality_gate, read_epg_store_meta, write_epg_store_meta, EpgStorePaths, PersistedEpgStoreMeta,
};

/// How a source's store was obtained for this run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EpgStoreOutcome {
    /// Still within its cache TTL; nothing was fetched.
    Fresh,
    /// Already refreshed earlier in this run (shared by several inputs).
    ReusedThisRun,
    /// Downloaded, parsed and published.
    Refreshed,
    /// Downloaded but rejected by the quality gate; the last known good store is served.
    Rejected(EpgQualityRejection),
    /// Fetch or parse failed; the last known good store is served.
    FailedUsingLastKnownGood(String),
}

impl EpgStoreOutcome {
    /// A problem worth reporting even though a store is available.
    pub fn warning(&self) -> Option<String> {
        match self {
            Self::Rejected(rejection) => Some(format!("quality gate rejected the update: {}", rejection.reason)),
            Self::FailedUsingLastKnownGood(error) => Some(format!("update failed, serving last known good: {error}")),
            Self::Fresh | Self::ReusedThisRun | Self::Refreshed => None,
        }
    }
}

/// A source's store, ready to read.
#[derive(Debug, Clone)]
pub struct AcquiredEpgStore {
    pub paths: EpgStorePaths,
    /// The raw document of the published store.
    pub raw_file: PathBuf,
    pub outcome: EpgStoreOutcome,
}

pub(super) fn source_extension(source_type: EpgSourceType) -> &'static str {
    match source_type {
        EpgSourceType::Xmltv => "xml",
        EpgSourceType::Ics => "ics",
    }
}

/// The store directory of `epg_source`, as used by `input`.
pub async fn epg_source_store_paths(
    epg_source: &EpgSource,
    input: &ConfigInput,
    storage_dir: &str,
) -> std::io::Result<EpgStorePaths> {
    match &epg_source.origin {
        EpgSourceOrigin::Shared { store_dir_name, .. } => {
            Ok(EpgStorePaths::shared(Path::new(storage_dir), store_dir_name))
        }
        EpgSourceOrigin::Inline | EpgSourceOrigin::Auto => {
            let base = input_scoped_base(input, storage_dir).await?;
            Ok(EpgStorePaths::input_scoped(&base, &super::epg_cache_key(epg_source)))
        }
    }
}

/// Input-scoped stores live in the input's storage directory, or beside its `persist` file when one is set.
async fn input_scoped_base(input: &ConfigInput, storage_dir: &str) -> std::io::Result<PathBuf> {
    if let Some(persist) = input.persist.as_deref().filter(|persist| !persist.is_empty()) {
        if let Some(parent) = tuliprox_core::utils::prepare_file_path(Some(persist), storage_dir, "")
            .and_then(|path| path.parent().map(Path::to_path_buf))
        {
            return Ok(parent);
        }
    }
    tuliprox_repository::get_input_storage_path(&input.name, storage_dir).await
}

/// The refresh policy for `input` in this run: a manual per-input override wins.
pub fn epg_policy_for_input<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &ConfigInput,
) -> InputRefreshPolicy {
    ctx.input_refresh
        .filter(|refresh| refresh.input_id == input.id)
        .map_or(ctx.epg_refresh_policy, |refresh| refresh.policy)
}

fn now_secs() -> i64 { i64::try_from(shared::utils::current_time_secs()).unwrap_or(i64::MAX) }

/// The input whose request settings a fetch uses: a shared source sends its own headers and method, never
/// those of whichever linked input happens to trigger the fetch.
fn fetch_input(epg_source: &EpgSource, input: &ConfigInput) -> ConfigInput {
    let mut fetch = input.clone();
    if epg_source.origin.is_shared() {
        fetch.headers.clone_from(&epg_source.headers);
        fetch.method = epg_source.method.unwrap_or_default();
        fetch.username = None;
        fetch.password = None;
    } else if let Some(method) = epg_source.method {
        fetch.method = method;
    }
    fetch
}

/// Brings the store of `epg_source` up to date (or reuses it) and returns where to read it.
///
/// Errors only when there is no usable store at all.
pub async fn acquire_epg_store<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    epg_source: &EpgSource,
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &ConfigInput,
    headers: Option<&reqwest::header::HeaderMap>,
    storage_dir: &str,
    policy: InputRefreshPolicy,
) -> Result<AcquiredEpgStore, TuliproxError> {
    let paths = epg_source_store_paths(epg_source, input, storage_dir)
        .await
        .map_err(|err| TuliproxError::Io(format!("Could not access epg store directory: {err}")))?;
    let raw_file = paths.raw_file(source_extension(epg_source.source_type));
    // Keyed by the request too: inputs that share a store directory (one `persist` path) but send different
    // headers must not reuse each other's refresh.
    let request_key = epg_download_key(epg_source, ctx, &fetch_input(epg_source, input), headers);
    let store_key: Arc<str> = Arc::from(format!("epg-store:{}|{request_key}", paths.dir.display()));

    // One acquisition per store at a time across the whole process: a playlist update and a standalone EPG
    // update run with separate contexts and permits, so a per-run lock would let both build into the same
    // staging files.
    let _store_guard = ctx.config.file_locks.write_lock(&paths.dir.join(EPG_STORE_ACQUIRE_LOCK)).await;
    if ctx.epg_downloads.lock().await.contains_key(&store_key) && raw_file.is_file() && paths.is_published() {
        return Ok(AcquiredEpgStore { paths, raw_file, outcome: EpgStoreOutcome::ReusedThisRun });
    }

    let mut meta = {
        let paths = paths.clone();
        tokio::task::spawn_blocking(move || read_epg_store_meta(&paths)).await.unwrap_or_default()
    };
    let published = paths.is_published() && raw_file.is_file();
    let now = now_secs();
    let ttl = epg_source.effective_cache_duration_seconds(input.cache_duration_seconds);
    // A source that has never published still honours the retry cooldown of its failed attempts.
    if !published && !policy.bypasses_cache() && !meta.cooldown_elapsed(now, ttl) {
        return Err(TuliproxError::ConfigEpg(format!(
            "EPG source {} failed recently and has no stored guide yet; waiting for the retry cooldown",
            sanitize_sensitive_info(&epg_source.url)
        )));
    }
    let due = !published
        || policy.bypasses_cache()
        || meta.is_refresh_due(now, ttl, epg_source.past_retention_seconds, epg_source.future_retention_seconds);
    if !due {
        debug!("Using cached epg store {}", paths.dir.display());
        return Ok(AcquiredEpgStore { paths, raw_file, outcome: EpgStoreOutcome::Fresh });
    }
    // A document still inside its TTL but without a store (the store files were removed, or the document was
    // placed there by hand) is parsed locally instead of being downloaded again.
    let reuse_document = !published && !policy.bypasses_cache() && is_file_fresh(&raw_file, ttl).await;

    meta.source_name = epg_source
        .origin
        .shared_name()
        .map_or_else(|| format!("{}:{}", input.name, epg_source_label(&epg_source.url)), ToString::to_string);
    meta.url_redacted = sanitize_sensitive_info(&epg_source.url).into_owned();
    meta.last_attempt_at = Some(now);

    let request = FetchRequest { headers, storage_dir, policy, reuse_document };
    let result = fetch_and_publish(epg_source, ctx, input, &request, &paths, &raw_file, &mut meta, now).await;
    let outcome = match result {
        Ok(outcome) => outcome,
        Err(error) => {
            let message = sanitize_sensitive_info(&error.to_string()).chars().take(300).collect::<String>();
            meta.status = if published { EpgStoreStatus::Degraded } else { EpgStoreStatus::Error };
            meta.last_error = Some(message.clone());
            persist_meta(&paths, &meta).await;
            if !published {
                return Err(error);
            }
            warn!("EPG source {} failed, serving its last known good store: {message}", meta.source_name);
            EpgStoreOutcome::FailedUsingLastKnownGood(message)
        }
    };
    if let EpgStoreOutcome::Rejected(rejection) = &outcome {
        if !published {
            return Err(TuliproxError::ConfigEpg(format!(
                "EPG source {} was rejected by its quality gate and has no earlier store: {}",
                meta.source_name, rejection.reason
            )));
        }
    }
    ctx.epg_downloads.lock().await.insert(store_key, raw_file.clone());
    Ok(AcquiredEpgStore { paths, raw_file, outcome })
}

async fn persist_meta(paths: &EpgStorePaths, meta: &PersistedEpgStoreMeta) {
    let (paths, meta) = (paths.clone(), meta.clone());
    match tokio::task::spawn_blocking(move || write_epg_store_meta(&paths, &meta)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => warn!("Failed to write EPG store meta: {err}"),
        Err(err) => warn!("Failed to write EPG store meta: {err}"),
    }
}

async fn is_file_fresh(path: &Path, ttl_secs: u64) -> bool {
    if ttl_secs == 0 {
        return false;
    }
    tokio::fs::metadata(path)
        .await
        .ok()
        .filter(std::fs::Metadata::is_file)
        .and_then(|metadata| metadata.modified().ok())
        .and_then(|modified| std::time::SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age.as_secs() < ttl_secs)
}

struct FetchRequest<'a> {
    headers: Option<&'a reqwest::header::HeaderMap>,
    storage_dir: &'a str,
    policy: InputRefreshPolicy,
    /// Parse the document already at the raw path instead of downloading.
    reuse_document: bool,
}

/// The document a candidate is built from: a fresh download, or the one already in place.
enum CandidateDocument {
    Downloaded { file: tempfile::TempPath, download_key: Arc<str> },
    InPlace,
}

#[allow(clippy::too_many_lines, clippy::too_many_arguments)]
async fn fetch_and_publish<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    epg_source: &EpgSource,
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &ConfigInput,
    request: &FetchRequest<'_>,
    paths: &EpgStorePaths,
    raw_file: &Path,
    meta: &mut PersistedEpgStoreMeta,
    now: i64,
) -> Result<EpgStoreOutcome, TuliproxError> {
    tokio::fs::create_dir_all(&paths.dir)
        .await
        .map_err(|err| TuliproxError::Io(format!("Could not create epg store directory: {err}")))?;
    let document_source = if request.reuse_document {
        CandidateDocument::InPlace
    } else {
        let file = tempfile::Builder::new()
            .prefix(".download-")
            .suffix(&format!(".{}", source_extension(epg_source.source_type)))
            .tempfile_in(&paths.dir)
            .map_err(|err| TuliproxError::Io(format!("Could not create epg download file: {err}")))?
            .into_temp_path();
        let download_key = download_raw(epg_source, ctx, input, request.headers, request.storage_dir, &file).await?;
        CandidateDocument::Downloaded { file, download_key }
    };
    let document_path: PathBuf = match &document_source {
        CandidateDocument::Downloaded { file, .. } => file.to_path_buf(),
        CandidateDocument::InPlace => raw_file.to_path_buf(),
    };

    let document =
        match epg_source.source_type {
            EpgSourceType::Xmltv => EpgIngestDocument::Xmltv,
            EpgSourceType::Ics => {
                let channel_id = epg_source.channel_id.clone().ok_or_else(|| {
                    TuliproxError::ConfigEpg("channel_id is required for ICS EPG sources".to_string())
                })?;
                EpgIngestDocument::Ics {
                    channel_id,
                    channel_title: epg_source.channel_title.clone(),
                    config: epg_source.ics.as_ref().ok_or_else(|| {
                        TuliproxError::ConfigEpg("ICS EPG source has no ics configuration".to_string())
                    })?,
                }
            }
        };
    let window = EpgIngestWindow {
        now,
        past_secs: epg_source.past_retention_seconds,
        future_secs: epg_source.future_retention_seconds,
    };
    let candidate = {
        let _raw_read = if matches!(document_source, CandidateDocument::InPlace) {
            Some(ctx.config.file_locks.read_lock(raw_file).await)
        } else {
            None
        };
        build_epg_store_candidate(&document_path, document, paths.clone(), window)
            .await
            .map_err(|err| TuliproxError::Io(format!("Could not parse epg source: {err}")))?
    };

    if let Some(quality) = epg_source.quality.as_ref().filter(|_| !request.policy.bypasses_quality()) {
        let retention = (candidate.past_secs, candidate.future_secs);
        if let Err(rejection) = evaluate_epg_quality_gate(quality, &candidate.stats, retention, meta, now) {
            candidate.discard();
            // The rejected document is deleted with its temp path; a later input must not try to reuse it.
            if let CandidateDocument::Downloaded { download_key, .. } = &document_source {
                ctx.epg_downloads.lock().await.remove(download_key);
            }
            warn!("EPG source {} rejected by its quality gate: {}", meta.source_name, rejection.reason);
            meta.status = if meta.has_published_store() { EpgStoreStatus::Degraded } else { EpgStoreStatus::Error };
            meta.quality_rejection = Some(rejection.clone());
            meta.last_error = Some(rejection.reason.clone());
            persist_meta(paths, meta).await;
            return Ok(EpgStoreOutcome::Rejected(rejection));
        }
    }

    // Readers of the store and of the raw document take the matching read locks.
    let _store_lock = ctx.config.file_locks.write_lock(&paths.lock_path()).await;
    let _raw_lock = ctx.config.file_locks.write_lock(raw_file).await;
    let (stats, publish_meta) = {
        let mut publish_meta = meta.clone();
        let stats = candidate.stats;
        tokio::task::spawn_blocking(move || candidate.publish(&mut publish_meta).map(|()| publish_meta))
            .await
            .map_err(|err| TuliproxError::Io(format!("Could not publish epg store: {err}")))?
            .map(|publish_meta| (stats, publish_meta))
            .map_err(|err| TuliproxError::Io(format!("Could not publish epg store: {err}")))?
    };
    *meta = publish_meta;
    // The trees are live now, so the meta records them before anything else can fail.
    meta.last_successful_update_at = Some(now);
    meta.status = EpgStoreStatus::Ok;
    meta.last_error = None;
    meta.quality_rejection = None;
    if let CandidateDocument::Downloaded { file, download_key } = document_source {
        match file.persist(raw_file) {
            Ok(()) => {
                let mut downloads = ctx.epg_downloads.lock().await;
                // Every other run entry that pointed at this document (or this store) now names other content.
                let store_prefix = format!("epg-store:{}|", paths.dir.display());
                downloads.retain(|key, path| {
                    key == &download_key || (path.as_path() != raw_file && !key.starts_with(&store_prefix))
                });
                downloads.insert(download_key, raw_file.to_path_buf());
            }
            Err(err) => {
                // Only the plugin-hook path reads the document; it keeps the previous one.
                warn!("Could not keep the document of EPG source {}: {}", meta.source_name, err.error);
                meta.last_error = Some(format!("could not keep the source document: {}", err.error));
            }
        }
    }
    persist_meta(paths, meta).await;
    info!(
        "EPG source {} updated: {} channels, {} programmes",
        meta.source_name, stats.channel_count, stats.programme_count
    );
    Ok(EpgStoreOutcome::Refreshed)
}

/// Downloads the document, reusing a download of the same request made earlier in this run.
///
/// Returns the run-level download key, so the caller can point it at the published document.
async fn download_raw<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    epg_source: &EpgSource,
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &ConfigInput,
    headers: Option<&reqwest::header::HeaderMap>,
    storage_dir: &str,
    target: &Path,
) -> Result<Arc<str>, TuliproxError> {
    let fetch = fetch_input(epg_source, input);
    let download_key = epg_download_key(epg_source, ctx, &fetch, headers);
    let _download_lock = ctx.get_input_lock(&download_key).await;
    let cached = ctx.epg_downloads.lock().await.get(&download_key).cloned();
    if let Some(downloaded) = cached {
        match link_or_copy_epg_file(&ctx.config.file_locks, &downloaded, target).await {
            Ok(true) => return Ok(download_key),
            Ok(false) => {}
            Err(err) => debug!("Failed to reuse epg download for input '{}' ({err}); downloading", input.name),
        }
    }
    debug!("Downloading epg for input '{}'", input.name);
    let path = request::get_input_epg_content_as_file(
        &ctx.config,
        &ctx.client,
        &fetch,
        request::InputEpgFileRequest {
            headers,
            storage_dir,
            url: &epg_source.url,
            persist_path: target,
            max_bytes: epg_download_limit(epg_source),
        },
    )
    .await?;
    ctx.epg_downloads.lock().await.insert(Arc::clone(&download_key), path);
    Ok(download_key)
}
