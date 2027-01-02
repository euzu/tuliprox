use crate::{
    metadata_sink::MetadataUpdateSink,
    parser::xmltv::TVGuide,
    processor::{EpgArtifact, PlaylistProcessingContext, RecentEpgDownloads},
};
use log::{debug, warn};
use shared::{
    concat_string,
    error::TuliproxError,
    model::{EventSink, InputFetchMethod, PluginHost},
    utils::{hash_bytes, hex_encode, sanitize_sensitive_info, short_hash},
};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_core::{
    model::{ConfigInput, EpgConfig, EpgSource, EpgSourceType, PersistedEpgSource, PersistedEpgSourceKind},
    utils::{add_prefix_to_filename, prepare_file_path, request},
};
use tuliprox_repository::get_input_storage_path;

pub async fn get_input_raw_epg_file_path(
    epg_source: &EpgSource,
    input: &ConfigInput,
    storage_dir: &str,
) -> std::io::Result<PathBuf> {
    let cache_key = epg_cache_key(epg_source);
    let file_prefix = short_hash(&cache_key);
    let suffix = epg_source_cache_suffix(epg_source.source_type);
    let extension = epg_source_cache_extension(epg_source.source_type);

    if let Some(persist_path) = input.persist.as_deref() {
        if !persist_path.is_empty() {
            if let Some(path) = prepare_file_path(input.persist.as_deref(), storage_dir, "").map(|path| {
                add_prefix_to_filename(&path, concat_string!(&file_prefix, "_epg_").as_str(), Some(extension))
            }) {
                return Ok(path);
            }
        }
    }

    let download_path = get_input_storage_path(&input.name, storage_dir).await?;
    Ok(download_path.join(format!("{file_prefix}{suffix}")))
}

// Used only by the playlist API's tests, which build EPG cache paths directly.
// Published under `test-support` because those tests live in another crate.
#[cfg(any(test, feature = "test-support"))]
pub async fn get_input_raw_xmltv_file_path(
    url: &str,
    input: &ConfigInput,
    storage_dir: &str,
) -> std::io::Result<PathBuf> {
    let source = EpgSource {
        name: None,
        account_input: None,
        source_type: EpgSourceType::Xmltv,
        url: url.to_string(),
        priority: 0,
        logo_override: false,
        channel_id: None,
        channel_title: None,
        match_names: Vec::new(),
        ics: None,
        cache_duration_seconds: None,
        generated: None,
    };
    get_input_raw_epg_file_path(&source, input, storage_dir).await
}

fn epg_cache_key(epg_source: &EpgSource) -> String {
    match epg_source.source_type {
        EpgSourceType::Xmltv => epg_source.url.clone(),
        EpgSourceType::Ics => {
            format!("ics|{}|{}", epg_source.url, epg_source.channel_id.as_deref().unwrap_or_default())
        }
        EpgSourceType::Generated => format!("generated|{}", epg_source.name.as_deref().unwrap_or_default()),
    }
}

fn epg_source_cache_suffix(source_type: EpgSourceType) -> &'static str {
    match source_type {
        EpgSourceType::Xmltv => "_epg.xml",
        EpgSourceType::Ics => "_epg.ics",
        // Generated sources have no file.
        EpgSourceType::Generated => "_epg.gen",
    }
}

fn epg_source_cache_extension(source_type: EpgSourceType) -> &'static str {
    match source_type {
        EpgSourceType::Xmltv => "xml",
        EpgSourceType::Ics => "ics",
        EpgSourceType::Generated => "gen",
    }
}

/// Route for an EPG source. An automatic source url is built from one account's base and
/// credentials, so the route of that account answers it; other urls route by the provider and
/// input their url selects.
fn epg_source_route(
    snapshot: &tuliprox_core::model::ProxySnapshot,
    input: &ConfigInput,
    url: &str,
) -> Result<tuliprox_core::model::ProxyRoute, TuliproxError> {
    snapshot.route_for_account_url(input, input.account_name_of_url(url), url)
}

/// The input that `epg_source` is fetched with: its account, headers and proxy. For an `auto` source of another
/// input that is the other input, whose credentials are part of the address.
fn epg_fetch_input<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    epg_source: &EpgSource,
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &ConfigInput,
) -> Result<Option<Arc<ConfigInput>>, TuliproxError> {
    let Some(account) = epg_source.account_input.as_ref().filter(|account| **account != input.name) else {
        return Ok(None);
    };
    let sources = ctx.config.sources.load();
    let found = sources.get_input_by_name(account).cloned();
    found
        .map(Some)
        .ok_or_else(|| TuliproxError::ConfigEpg(format!("Input '{account}' of an EPG source does not exist")))
}

/// Whether the account that delivers `epg_source` must not be contacted: its input is in maintenance,
/// switched off or has no valid account left.
fn is_epg_account_paused<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    epg_source: &EpgSource,
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &ConfigInput,
) -> bool {
    let Some(account) = epg_source.account_input.as_deref() else { return false };
    if ctx.is_input_in_maintenance(account) {
        return true;
    }
    let is_unusable = |account: &ConfigInput| {
        !account.account_slots().any(|slot| slot.enabled && !tuliprox_core::model::is_input_expired(slot.exp_date))
    };
    match epg_fetch_input(epg_source, ctx, input) {
        Ok(Some(account)) => is_unusable(&account),
        Ok(None) => is_unusable(input),
        // The download reports the missing input.
        Err(_) => false,
    }
}

async fn download_epg_file<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    epg_source: &EpgSource,
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &ConfigInput,
    headers: Option<&reqwest::header::HeaderMap>,
    storage_dir: &str,
) -> Result<PathBuf, TuliproxError> {
    debug!("Getting epg file path for url: {}", sanitize_sensitive_info(&epg_source.url));
    let persist_file_path = get_input_raw_epg_file_path(epg_source, input, storage_dir)
        .await
        .map_err(|e| TuliproxError::Io(format!("Could not access epg file download directory: {e}")))?;

    // A guide refresh was asked for, so a valid cache does not answer it.
    let cache_duration_seconds = if ctx.epg_refresh.is_some() {
        0
    } else {
        epg_source.cache_duration_seconds.unwrap_or(input.cache_duration_seconds)
    };
    if cache_duration_seconds > 0 {
        let _cache_lock = ctx.config.file_locks.read_lock(&persist_file_path).await;
        if let Ok(metadata) = tokio::fs::metadata(&persist_file_path).await {
            if let Ok(modified) = metadata.modified() {
                if let Ok(elapsed) = std::time::SystemTime::now().duration_since(modified) {
                    if elapsed.as_secs() < cache_duration_seconds {
                        debug!("Using cached epg file: {}", persist_file_path.display());
                        return Ok(persist_file_path);
                    }
                }
            }
        }
    }

    // The file and its age belong to `input`, the request to the account behind the address.
    let account_input = epg_fetch_input(epg_source, ctx, input)?;
    let input = account_input.as_deref().unwrap_or(input);

    // The route of the account that serves this EPG URL, and the client it belongs to. It is part of
    // the download key: two inputs can fetch the same url through different proxies. An automatic
    // EPG url carries the credentials of one account, so that account's route answers it.
    let route = ctx
        .http_clients
        .as_ref()
        .map(|clients| epg_source_route(&clients.proxy_manager.snapshot(), input, &epg_source.url))
        .transpose()?
        .map(std::sync::Arc::new);
    let download_key = epg_download_key(epg_source, ctx, input, headers, route.as_deref());
    let _download_lock = ctx.get_input_lock(&download_key).await;

    // This run's own download first, then a recent one of a parallel run.
    let own_artifact = ctx.epg_downloads.lock().await.get(&download_key).cloned();
    let cached_artifact = match own_artifact {
        Some(artifact) => Some(artifact),
        // A guide refresh wants the current guide, not the one another run fetched a minute ago.
        None if ctx.epg_refresh.is_some() => None,
        None => RecentEpgDownloads::shared().lock().await.get(&download_key),
    };

    if let Some(artifact) = cached_artifact {
        match link_or_copy_epg_file(&ctx.config.file_locks, artifact.path(), &persist_file_path).await {
            Ok(true) => return Ok(persist_file_path),
            Ok(false) => {}
            Err(err) => {
                debug!("Failed to reuse cached epg file for input '{}' ({err}); falling back to download", input.name);
            }
        }
    }

    debug!("Downloading epg for input '{}'", input.name);
    let client = tuliprox_core::model::client_for_route(route.as_deref(), &ctx.client);
    let max_bytes = epg_download_limit(epg_source);
    let request = request::InputEpgFileRequest {
        headers,
        storage_dir,
        url: &epg_source.url,
        persist_path: &persist_file_path,
        max_bytes,
    };
    let Some(artifact_path) = epg_artifact_path(storage_dir, &download_key).await else {
        // Without a place to pin it the download is still used, just not shared.
        return request::get_input_epg_content_as_file(&ctx.config, &client, input, route.as_deref(), request).await;
    };
    // Pinned while the download still holds its write lock: another input with the same persist
    // file cannot swap in its own content between the download and the artifact.
    let (path, pinned) = request::get_input_epg_content_as_pinned_file(
        &ctx.config,
        &client,
        input,
        route.as_deref(),
        request,
        &artifact_path,
    )
    .await?;
    if pinned {
        let artifact = Arc::new(EpgArtifact::new(artifact_path));
        ctx.epg_downloads.lock().await.insert(Arc::clone(&download_key), Arc::clone(&artifact));
        let evicted =
            RecentEpgDownloads::shared().lock().await.insert(download_key, artifact, std::time::Instant::now());
        drop(evicted);
    } else {
        warn!("Could not cache an immutable EPG artifact for input '{}'", input.name);
    }
    Ok(path)
}

/// A fresh artifact path for `download_key`, after removing what a crashed process left there.
async fn epg_artifact_path(storage_dir: &str, download_key: &str) -> Option<PathBuf> {
    static NEXT_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

    let key_dir_name = download_key.strip_prefix("epg:").unwrap_or(download_key);
    let dir = Path::new(storage_dir).join(".epg-cache").join(key_dir_name);
    if let Err(err) = tokio::fs::create_dir_all(&dir).await {
        warn!("Could not create epg artifact directory {}: {err}", dir.display());
        return None;
    }
    let own_prefix = format!("pid-{}-", std::process::id());
    prune_foreign_epg_artifacts(&dir, &own_prefix).await;
    let generation = NEXT_GENERATION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    Some(dir.join(format!("{own_prefix}{generation}.epg")))
}

/// Another process sharing the storage dir may still read its artifacts; only day-old ones are leftovers.
const FOREIGN_EPG_ARTIFACT_AGE: std::time::Duration = std::time::Duration::from_hours(24);

/// Removes artifacts a crashed process left in `dir`; this process drops its own when their handles go.
async fn prune_foreign_epg_artifacts(dir: &Path, own_prefix: &str) {
    let Ok(mut entries) = tokio::fs::read_dir(dir).await else { return };
    while let Ok(Some(entry)) = entries.next_entry().await {
        let path = entry.path();
        let is_artifact = path.extension().is_some_and(|ext| ext == "epg");
        if !is_artifact || entry.file_name().to_str().is_none_or(|name| name.starts_with(own_prefix)) {
            continue;
        }
        let old = entry
            .metadata()
            .await
            .ok()
            .and_then(|meta| meta.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= FOREIGN_EPG_ARTIFACT_AGE);
        if old {
            if let Err(err) = tokio::fs::remove_file(&path).await {
                debug!("Could not remove leftover EPG artifact {}: {err}", path.display());
            }
        }
    }
}

fn push_len_prefixed(buf: &mut Vec<u8>, bytes: &[u8]) {
    buf.extend_from_slice(&u64::try_from(bytes.len()).unwrap_or(u64::MAX).to_be_bytes());
    buf.extend_from_slice(bytes);
}

/// Computes an opaque hash key for deduplicating EPG downloads within a run.
///
/// The raw key includes credentials in the source URL and request headers, so it
/// is hashed before storage and never logged.
fn epg_download_key<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    epg_source: &EpgSource,
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &ConfigInput,
    headers: Option<&reqwest::header::HeaderMap>,
    route: Option<&tuliprox_core::model::ProxyRoute>,
) -> Arc<str> {
    let custom_headers = headers
        .map(|h| h.iter().map(|(k, v)| (k.as_str().to_string(), v.as_bytes().to_vec())).collect::<HashMap<_, _>>());
    let (default_user_agent, disabled_headers) = {
        let config = ctx.config.config.load();
        (config.default_user_agent.clone(), config.get_disabled_headers())
    };
    let effective_headers = request::get_request_headers(
        Some(&input.headers),
        custom_headers.as_ref(),
        disabled_headers.as_ref(),
        default_user_agent.as_deref(),
    );
    let mut header_entries: Vec<(&str, &[u8])> =
        effective_headers.iter().map(|(name, value)| (name.as_str(), value.as_bytes())).collect();
    header_entries.sort_unstable();

    let mut key_bytes = Vec::new();
    key_bytes.extend_from_slice(b"tuliprox.epg-download-key.v1");
    key_bytes.push(match epg_source.source_type {
        EpgSourceType::Xmltv => 0,
        EpgSourceType::Ics => 1,
        EpgSourceType::Generated => 2,
    });
    key_bytes.push(match input.method {
        InputFetchMethod::GET => 0,
        InputFetchMethod::POST => 1,
    });
    push_len_prefixed(&mut key_bytes, epg_source.url.as_bytes());
    // A `provider://` url fetches from the provider's current urls: a reload that changes them is another download.
    let provider_urls =
        input.get_resolve_provider(&epg_source.url).map(|provider| provider.urls.clone()).unwrap_or_default();
    key_bytes.extend_from_slice(&u64::try_from(provider_urls.len()).unwrap_or(u64::MAX).to_be_bytes());
    for url in &provider_urls {
        push_len_prefixed(&mut key_bytes, url.as_bytes());
    }
    // The proxy definition decides the response as much as the url: a region-bound guide is not
    // another input's guide fetched through another proxy.
    push_len_prefixed(&mut key_bytes, route.map_or("none", |route| route.fingerprint.as_ref()).as_bytes());
    key_bytes.extend_from_slice(&u64::try_from(header_entries.len()).unwrap_or(u64::MAX).to_be_bytes());
    for (name, value) in header_entries {
        push_len_prefixed(&mut key_bytes, name.as_bytes());
        push_len_prefixed(&mut key_bytes, value);
    }
    match epg_download_limit(epg_source) {
        None => key_bytes.push(0),
        Some(limit) => {
            key_bytes.push(1);
            key_bytes.extend_from_slice(&limit.to_be_bytes());
        }
    }

    let digest = hash_bytes(&key_bytes);
    Arc::from(format!("epg:{}", hex_encode(digest.as_ref())))
}

fn epg_cache_parent(path: &Path) -> &Path {
    path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."))
}

async fn copy_epg_file_atomically(source_path: &Path, dest_path: &Path) -> Result<bool, TuliproxError> {
    let parent = epg_cache_parent(dest_path);
    let temp_file = tempfile::Builder::new()
        .prefix(".tuliprox-epg-copy-")
        .suffix(".tmp")
        .tempfile_in(parent)
        .map_err(|e| TuliproxError::Io(format!("Could not create temp epg cache file: {e}")))?;
    if let Err(err) = tokio::fs::copy(source_path, temp_file.path()).await {
        if err.kind() == std::io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(TuliproxError::Io(format!(
            "Could not copy cached epg file {} to {}: {err}",
            source_path.display(),
            dest_path.display()
        )));
    }
    temp_file.persist(dest_path).map_err(|e| {
        TuliproxError::Io(format!("Could not persist copied epg file {}: {}", dest_path.display(), e.error))
    })?;
    Ok(true)
}

#[cfg(test)]
tokio::task_local! {
    static TEST_HARD_LINK_FAILURE: bool;
}

async fn hard_link_to_temp(source_path: &Path, parent: &Path) -> std::io::Result<tempfile::TempPath> {
    #[cfg(test)]
    if TEST_HARD_LINK_FAILURE.try_with(|fail| *fail).unwrap_or(false) {
        return Err(std::io::Error::new(std::io::ErrorKind::CrossesDevices, "simulated hard-link failure"));
    }

    let source = source_path.to_path_buf();
    let parent_dir = parent.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let temp_file = tempfile::Builder::new()
            .prefix(".tuliprox-epg-link-")
            .suffix(".tmp")
            .make_in(&parent_dir, |temp_path| std::fs::hard_link(&source, temp_path))?;
        Ok(temp_file.into_temp_path())
    })
    .await
    .map_err(std::io::Error::other)?
}

async fn link_or_copy_epg_file(
    file_locks: &tuliprox_core::utils::FileLockManager,
    source_path: &Path,
    dest_path: &Path,
) -> Result<bool, TuliproxError> {
    if source_path == dest_path {
        let _read_lock = file_locks.read_lock(dest_path).await;
        return Ok(tokio::fs::metadata(dest_path).await.is_ok_and(|metadata| metadata.is_file()));
    }

    {
        let _source_lock = file_locks.read_lock(source_path).await;
        if !tokio::fs::metadata(source_path).await.is_ok_and(|metadata| metadata.is_file()) {
            return Ok(false);
        }
    }

    let _dest_lock = file_locks.write_lock(dest_path).await;
    let parent = epg_cache_parent(dest_path);
    tokio::fs::create_dir_all(parent)
        .await
        .map_err(|e| TuliproxError::Io(format!("Could not create epg cache directory {}: {e}", parent.display())))?;

    match hard_link_to_temp(source_path, parent).await {
        Ok(temp_link) => {
            let rename_result = tokio::fs::rename(&temp_link, dest_path).await;
            drop(temp_link);
            rename_result.map_err(|err| {
                TuliproxError::Io(format!("Could not replace existing epg cache file {}: {err}", dest_path.display()))
            })?;
            Ok(true)
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(link_err) => {
            debug!(
                "Hard-linking cached epg file {} to {} failed ({link_err}); falling back to copy",
                source_path.display(),
                dest_path.display()
            );
            copy_epg_file_atomically(source_path, dest_path).await
        }
    }
}

fn epg_download_limit(epg_source: &EpgSource) -> Option<u64> {
    match epg_source.source_type {
        EpgSourceType::Xmltv | EpgSourceType::Generated => None,
        EpgSourceType::Ics => epg_source.ics.as_ref().map(|config| config.max_download_bytes),
    }
}

async fn cleanup_unlisted_epg_files(
    file_locks: &tuliprox_core::utils::FileLockManager,
    keep_files: &[PathBuf],
    suffix: &str,
) -> std::io::Result<()> {
    let keep_set: HashSet<&Path> = keep_files.iter().map(PathBuf::as_path).collect();
    let directories: HashSet<&Path> = keep_files.iter().filter_map(|file| file.parent()).collect();

    for directory in directories {
        let mut entries = tokio::fs::read_dir(directory).await?;
        while let Some(entry) = entries.next_entry().await? {
            let path = entry.path();
            let suffix_matches =
                path.file_name().and_then(|name| name.to_str()).is_some_and(|name| name.ends_with(suffix));
            if keep_set.contains(path.as_path()) || !suffix_matches {
                continue;
            }

            let _file_lock = file_locks.write_lock(&path).await;
            if tokio::fs::metadata(&path).await.is_ok_and(|metadata| metadata.is_file()) {
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => log::trace!("Deleted {:?}", path.display()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => return Err(err),
                }
            }
        }
    }

    Ok(())
}

pub fn epg_source_label(raw_url: &str) -> String {
    if raw_url.eq_ignore_ascii_case("auto") {
        return "auto".to_string();
    }
    if let Some(file_path) = raw_url.strip_prefix("file://") {
        if let Some(name) = std::path::Path::new(file_path).file_name().and_then(|s| s.to_str()) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
        return "file".to_string();
    }
    if let Ok(parsed) = reqwest::Url::parse(raw_url) {
        if let Some(host) = parsed.host_str() {
            return host.to_string();
        }
        if let Some(name) = std::path::Path::new(parsed.path()).file_name().and_then(|s| s.to_str()) {
            if !name.is_empty() {
                return name.to_string();
            }
        }
    }
    if let Some(name) = std::path::Path::new(raw_url).file_name().and_then(|s| s.to_str()) {
        if !name.is_empty() {
            return name.to_string();
        }
    }
    "epg".to_string()
}

enum EpgFetchOutcome {
    Success { source_idx: usize, label: String, timestamp: u64 },
    Failure { source_idx: usize, label: String, timestamp: u64, error: String },
}

pub async fn get_xmltv<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &ConfigInput,
    headers: Option<&reqwest::header::HeaderMap>,
    storage_dir: &str,
) -> (Option<TVGuide>, Vec<TuliproxError>) {
    match &input.epg {
        None => (None, vec![]),
        Some(epg_config) if ctx.is_input_in_maintenance(&input.name) => {
            persisted_epg_for_maintenance(ctx, input, epg_config, storage_dir).await
        }
        Some(epg_config) => {
            let mut errors = vec![];
            let mut file_paths = vec![];
            let mut stored_file_paths = vec![];
            let mut fetch_outcomes = Vec::with_capacity(epg_config.sources.len());

            for (source_idx, epg_source) in epg_config.sources.iter().enumerate() {
                // A generated guide is built from the playlist, there is nothing to download.
                if epg_source.source_type == EpgSourceType::Generated {
                    continue;
                }
                let label = epg_source_label(&epg_source.url);
                let now = shared::utils::current_time_secs();
                let is_paused = is_epg_account_paused(epg_source, ctx, input);
                let is_kept = is_paused
                    || ctx.epg_refresh.as_deref().is_some_and(|refresh| !refresh.selects(epg_source.name.as_deref()));
                if is_kept {
                    if let Some(path) = stored_epg_file(epg_source, input, storage_dir).await {
                        stored_file_paths.push(path.clone());
                        match persisted_source_from_config(epg_source, source_idx, path) {
                            Ok(persisted) => file_paths.push(persisted),
                            Err(err) => errors.push(err),
                        }
                        continue;
                    }
                }
                // A paused account is not contacted, also not for the guide of another input.
                if is_paused {
                    continue;
                }
                match download_epg_file(epg_source, ctx, input, headers, storage_dir).await {
                    Ok(file_path) => {
                        fetch_outcomes.push(EpgFetchOutcome::Success { source_idx, label, timestamp: now });
                        stored_file_paths.push(file_path.clone());
                        match persisted_source_from_config(epg_source, source_idx, file_path) {
                            Ok(persisted) => file_paths.push(persisted),
                            Err(err) => errors.push(err),
                        }
                    }
                    Err(err) => {
                        let err_str = err.to_string();
                        let sanitized = sanitize_sensitive_info(&err_str);
                        let short_err = sanitized.chars().take(200).collect::<String>();
                        fetch_outcomes.push(EpgFetchOutcome::Failure {
                            source_idx,
                            label,
                            timestamp: now,
                            error: short_err,
                        });
                        errors.push(err);
                        // A refresh of the guide must not take away the guide the target already has.
                        if ctx.epg_refresh.is_some() {
                            if let Some(path) = stored_epg_file(epg_source, input, storage_dir).await {
                                stored_file_paths.push(path.clone());
                                file_paths.extend(persisted_source_from_config(epg_source, source_idx, path).ok());
                            }
                        }
                    }
                }
            }

            let input_storage = crate::input_cache::resolve_input_storage_path(storage_dir, &input.name).await;
            // Cluster acquisition and input completion also modify this status file.
            let input_lock = ctx.get_input_lock(&input.name).await;
            let source_count = epg_config.sources.len();
            crate::input_cache::update_input_status(&input_storage, move |status| {
                for outcome in fetch_outcomes {
                    match outcome {
                        EpgFetchOutcome::Success { source_idx, label, timestamp } => {
                            crate::input_cache::update_epg_source_success(status, source_idx, label, timestamp);
                        }
                        EpgFetchOutcome::Failure { source_idx, label, timestamp, error } => {
                            crate::input_cache::update_epg_source_failure(status, source_idx, label, timestamp, error);
                        }
                    }
                }
                status.epg_sources.truncate(source_count);
                true
            })
            .await;
            drop(input_lock);

            for suffix in ["_epg.xml", "_epg.ics"] {
                if let Err(err) = cleanup_unlisted_epg_files(&ctx.config.file_locks, &stored_file_paths, suffix).await {
                    warn!("Failed to clean up stale {suffix} files: {err}");
                }
            }

            if file_paths.is_empty() {
                (None, errors)
            } else {
                (Some(TVGuide::new(file_paths).with_file_locks(std::sync::Arc::clone(&ctx.config.file_locks))), errors)
            }
        }
    }
}

/// The file of the last successful download of `epg_source`, when there is one.
async fn stored_epg_file(epg_source: &EpgSource, input: &ConfigInput, storage_dir: &str) -> Option<PathBuf> {
    let path = get_input_raw_epg_file_path(epg_source, input, storage_dir).await.ok()?;
    tokio::fs::metadata(&path).await.is_ok_and(|metadata| metadata.is_file()).then_some(path)
}

/// The EPG files fetched last, without contacting any source and without cleanup:
/// deleting "unlisted" files here would throw away exactly what maintenance keeps.
async fn persisted_epg_for_maintenance<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    input: &ConfigInput,
    epg_config: &EpgConfig,
    storage_dir: &str,
) -> (Option<TVGuide>, Vec<TuliproxError>) {
    debug!("Input '{}' is in maintenance; using its persisted epg", input.name);
    let mut errors = vec![];
    let mut file_paths = vec![];
    for (source_idx, epg_source) in epg_config.sources.iter().enumerate() {
        if epg_source.source_type == EpgSourceType::Generated {
            continue;
        }
        if let Some(path) = stored_epg_file(epg_source, input, storage_dir).await {
            match persisted_source_from_config(epg_source, source_idx, path) {
                Ok(persisted) => file_paths.push(persisted),
                Err(err) => errors.push(err),
            }
        }
    }
    if file_paths.is_empty() {
        (None, errors)
    } else {
        (Some(TVGuide::new(file_paths).with_file_locks(std::sync::Arc::clone(&ctx.config.file_locks))), errors)
    }
}

fn persisted_source_from_config(
    epg_source: &EpgSource,
    source_idx: usize,
    file_path: PathBuf,
) -> Result<PersistedEpgSource, TuliproxError> {
    let kind = match epg_source.source_type {
        EpgSourceType::Xmltv => PersistedEpgSourceKind::Xmltv,
        EpgSourceType::Ics => {
            let channel_id = epg_source
                .channel_id
                .clone()
                .ok_or_else(|| TuliproxError::ConfigEpg("channel_id is required for ICS EPG sources".to_string()))?;
            PersistedEpgSourceKind::Ics {
                channel_id,
                channel_title: epg_source.channel_title.clone(),
                match_names: epg_source.match_names.clone(),
                config: Box::new(epg_source.ics.clone().unwrap_or_default()),
            }
        }
        EpgSourceType::Generated => {
            return Err(TuliproxError::ConfigEpg("a generated EPG source has no file".to_string()));
        }
    };

    Ok(PersistedEpgSource {
        file_path,
        priority: epg_source.priority,
        logo_override: epg_source.logo_override,
        kind,
        source_idx,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::utils::Internable;
    use tempfile::tempdir;
    use tuliprox_core::{model::ConfigInput, utils::FileLockManager};

    fn source(source_type: EpgSourceType, url: &str, channel_id: Option<&str>) -> EpgSource {
        EpgSource {
            name: None,
            account_input: None,
            source_type,
            url: url.to_string(),
            priority: 0,
            logo_override: false,
            channel_id: channel_id.map(Internable::intern),
            channel_title: None,
            match_names: Vec::new(),
            ics: None,
            cache_duration_seconds: None,
            generated: None,
        }
    }

    #[tokio::test]
    async fn epg_cache_path_uses_xmltv_suffix() {
        let dir = tempdir().expect("temp dir");
        let input = ConfigInput { name: "input".intern(), ..ConfigInput::default() };
        let path = get_input_raw_epg_file_path(
            &source(EpgSourceType::Xmltv, "https://example.com/xmltv.xml", None),
            &input,
            dir.path().to_string_lossy().as_ref(),
        )
        .await
        .expect("path");
        assert!(path.to_string_lossy().ends_with("_epg.xml"));
    }

    #[tokio::test]
    async fn epg_cache_path_uses_ics_suffix() {
        let dir = tempdir().expect("temp dir");
        let input = ConfigInput { name: "input".intern(), ..ConfigInput::default() };
        let path = get_input_raw_epg_file_path(
            &source(EpgSourceType::Ics, "https://example.com/f1.ics", Some("f1.calendar")),
            &input,
            dir.path().to_string_lossy().as_ref(),
        )
        .await
        .expect("path");
        assert!(path.to_string_lossy().ends_with("_epg.ics"));
    }

    #[tokio::test]
    async fn same_ics_url_with_different_channel_id_gets_different_cache_path() {
        let dir = tempdir().expect("temp dir");
        let input = ConfigInput { name: "input".intern(), ..ConfigInput::default() };
        let first = get_input_raw_epg_file_path(
            &source(EpgSourceType::Ics, "https://example.com/calendar.ics", Some("one")),
            &input,
            dir.path().to_string_lossy().as_ref(),
        )
        .await
        .expect("first path");
        let second = get_input_raw_epg_file_path(
            &source(EpgSourceType::Ics, "https://example.com/calendar.ics", Some("two")),
            &input,
            dir.path().to_string_lossy().as_ref(),
        )
        .await
        .expect("second path");
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn epg_cleanup_waits_for_readers_and_only_removes_unlisted_matching_files() {
        let dir = tempdir().expect("temp dir");
        let keep = dir.path().join("keep_epg.ics");
        let stale = dir.path().join("stale_epg.ics");
        let other = dir.path().join("other_epg.xml");
        tokio::fs::write(&keep, b"keep").await.expect("write kept file");
        tokio::fs::write(&stale, b"stale").await.expect("write stale file");
        tokio::fs::write(&other, b"other").await.expect("write non-matching file");
        let file_locks = FileLockManager::default();
        let read_guard = file_locks.read_lock(&stale).await;
        let keep_files = vec![keep.clone()];
        let cleanup = cleanup_unlisted_epg_files(&file_locks, &keep_files, "_epg.ics");
        tokio::pin!(cleanup);

        assert!(tokio::time::timeout(std::time::Duration::from_millis(25), cleanup.as_mut()).await.is_err());
        assert!(stale.exists());

        drop(read_guard);
        cleanup.await.expect("cleanup after reader release");
        assert!(keep.exists());
        assert!(!stale.exists());
        assert!(other.exists());
    }

    #[test]
    fn xmltv_source_does_not_apply_ics_download_limit() {
        let mut epg_source = source(EpgSourceType::Xmltv, "https://example.com/xmltv.xml", None);
        epg_source.ics = Some(tuliprox_core::model::IcsEpgSourceConfig {
            max_download_bytes: 123,
            ..tuliprox_core::model::IcsEpgSourceConfig::default()
        });

        assert_eq!(epg_download_limit(&epg_source), None);
    }

    #[test]
    fn ics_source_applies_configured_download_limit() {
        let mut epg_source = source(EpgSourceType::Ics, "https://example.com/calendar.ics", Some("calendar"));
        epg_source.ics = Some(tuliprox_core::model::IcsEpgSourceConfig {
            max_download_bytes: 123,
            ..tuliprox_core::model::IcsEpgSourceConfig::default()
        });

        assert_eq!(epg_download_limit(&epg_source), Some(123));
    }

    #[test]
    fn test_epg_error_truncation_multibyte_utf8() {
        // Multi-byte Unicode: Euro symbol € is 3 bytes (0xE2, 0x82, 0xAC).
        // 250 Euro characters = 750 bytes. Byte slicing at [..200] would split in the middle of a char and panic.
        let raw = "€".repeat(250);
        let truncated: String = raw.chars().take(200).collect();
        assert_eq!(truncated.chars().count(), 200);
        assert_eq!(truncated, "€".repeat(200));

        // Mixed 4-byte emoji and ASCII
        let mixed = format!("Error: {}", "🔥".repeat(250));
        let truncated_mixed: String = mixed.chars().take(200).collect();
        assert_eq!(truncated_mixed.chars().count(), 200);
        assert!(truncated_mixed.starts_with("Error: 🔥"));
    }

    struct MockEpgResponse {
        status: &'static str,
        body: String,
        wait_for: Option<tokio::sync::oneshot::Receiver<()>>,
        entered: Option<tokio::sync::oneshot::Sender<()>>,
    }

    impl MockEpgResponse {
        fn ok(body: impl Into<String>) -> Self {
            Self { status: "200 OK", body: body.into(), wait_for: None, entered: None }
        }

        fn error(status: &'static str) -> Self {
            Self { status, body: "error".to_string(), wait_for: None, entered: None }
        }
    }

    struct RecordingEpgServer {
        base_url: String,
        requests: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        task: tokio::task::JoinHandle<()>,
    }

    impl RecordingEpgServer {
        async fn start_with_responses(responses: Vec<MockEpgResponse>, default_body: String) -> Self {
            use std::collections::VecDeque;
            use tokio::io::{AsyncReadExt, AsyncWriteExt};

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind local epg test server");
            let base_url = format!("http://{}", listener.local_addr().expect("local addr"));
            let requests = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let requests_ref = std::sync::Arc::clone(&requests);
            let queue = std::sync::Arc::new(tokio::sync::Mutex::new(VecDeque::from(responses)));
            let task = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else {
                        break;
                    };
                    let requests_ref = std::sync::Arc::clone(&requests_ref);
                    let queue = std::sync::Arc::clone(&queue);
                    let default_body = default_body.clone();
                    tokio::spawn(async move {
                        let mut bytes = Vec::new();
                        loop {
                            let mut chunk = [0_u8; 1024];
                            let len = socket.read(&mut chunk).await.expect("read request");
                            if len == 0 {
                                return;
                            }
                            bytes.extend_from_slice(&chunk[..len]);
                            if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                                break;
                            }
                        }
                        let req_text = String::from_utf8_lossy(&bytes).into_owned();
                        let target = req_text
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or_default()
                            .to_string();
                        requests_ref.lock().expect("lock requests").push(target);

                        let next = queue.lock().await.pop_front();
                        let (status, body) = match next {
                            Some(mut resp) => {
                                if let Some(entered) = resp.entered.take() {
                                    let _ = entered.send(());
                                }
                                if let Some(wait_for) = resp.wait_for.take() {
                                    let _ = wait_for.await;
                                }
                                (resp.status, resp.body)
                            }
                            None => ("200 OK", default_body),
                        };

                        let response = format!(
                            "HTTP/1.1 {status}\r\nContent-Type: application/xml\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = socket.write_all(response.as_bytes()).await;
                    });
                }
            });
            Self { base_url, requests, task }
        }

        async fn start(body: impl Into<String>) -> Self { Self::start_with_responses(Vec::new(), body.into()).await }

        fn request_count(&self) -> usize { self.requests.lock().expect("lock requests").len() }
    }

    impl Drop for RecordingEpgServer {
        fn drop(&mut self) { self.task.abort(); }
    }

    fn test_epg_context(storage_dir: &Path) -> PlaylistProcessingContext<shared::model::NoopSink> {
        use arc_swap::{ArcSwap, ArcSwapOption};
        use shared::model::ConfigPaths;
        use std::sync::Arc;
        use tuliprox_core::model::{
            AppConfig, Config, MediaToolCapabilities, ResourceRetryConfig, ReverseProxyConfig, SourcesConfig,
        };

        let config = Config {
            storage_dir: storage_dir.to_string_lossy().into_owned(),
            reverse_proxy: Some(ReverseProxyConfig {
                resource_rewrite_disabled: false,
                rewrite_secret: None,
                resource_retry: ResourceRetryConfig { max_attempts: 1, ..ResourceRetryConfig::default() },
                disabled_header: None,
                stream: None,
                cache: None,
                rate_limit: None,
                geoip: None,
                stream_history: None,
                qos_aggregation: None,
                hls_cache: None,
                hls_origin_telemetry: None,
                trusted_proxies: vec![],
            }),
            ..Config::default()
        };
        config.update_runtime();

        let paths = ConfigPaths {
            home_path: String::new(),
            config_path: String::new(),
            storage_path: storage_dir.to_string_lossy().into_owned(),
            config_file_path: String::new(),
            sources_file_path: String::new(),
            mapping_file_path: None,
            mapping_files_used: None,
            template_file_path: None,
            template_files_used: None,
            failover_file_path: None,
            api_proxy_file_path: String::new(),
            custom_stream_response_path: None,
        };
        let app_config = Arc::new(AppConfig {
            config: Arc::new(ArcSwap::from_pointee(config)),
            sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
            hdhomerun: Arc::new(ArcSwapOption::default()),
            plugins: Arc::default(),
            api_proxy: Arc::new(ArcSwapOption::default()),
            file_locks: Arc::new(FileLockManager::default()),
            paths: Arc::new(ArcSwap::from_pointee(paths)),
            custom_stream_response: Arc::new(ArcSwapOption::default()),
            access_token_secret: [0; 32],
            encrypt_secret: [0; 16],
            media_tools: Arc::new(MediaToolCapabilities::new()),
            failover: Arc::default(),
        });
        let client = reqwest::Client::builder().no_proxy().build().expect("no-proxy client");
        PlaylistProcessingContext::for_epg_test(app_config, client)
    }

    fn xmltv_body(channel_id: &str) -> String {
        format!(
            "<?xml version=\"1.0\"?><tv><channel id=\"{channel_id}\"><display-name>{channel_id}</display-name></channel></tv>"
        )
    }

    fn xmltv_input(name: &str, url: &str) -> ConfigInput {
        ConfigInput {
            name: name.intern(),
            epg: Some(EpgConfig {
                sources: vec![source(EpgSourceType::Xmltv, url, None)],
                configured_sources: None,
                smart_match: None,
            }),
            ..ConfigInput::default()
        }
    }

    fn epg_clients_for(
        config: &tuliprox_core::model::Config,
        sources: &tuliprox_core::model::SourcesConfig,
    ) -> Arc<tuliprox_core::model::HttpClients> {
        use tuliprox_core::model::{
            proxy_fingerprints, HttpClients, ProxyAssignments, ProxyClientSet, ProxyManager, ProxySelection,
            ProxySnapshot,
        };
        let assignments = ProxyAssignments::from_config(config, sources, true).expect("assignments");
        let mut clients = HashMap::new();
        for selection in [
            ProxySelection::Default,
            ProxySelection::Direct,
            ProxySelection::Named("vpn-a".into()),
            ProxySelection::Named("vpn-b".into()),
        ] {
            clients.insert(selection, Arc::new(ProxyClientSet::direct().expect("client set")));
        }
        let snapshot = ProxySnapshot::new(assignments, clients).with_fingerprints(proxy_fingerprints(config));
        let direct = reqwest::Client::builder().no_proxy().build().expect("direct client");
        Arc::new(HttpClients::new(
            direct.clone(),
            direct.clone(),
            direct.clone(),
            direct.clone(),
            direct,
            Arc::new(ProxyManager::new(snapshot)),
        ))
    }

    fn named_proxy(name: &str, input_name: &str) -> tuliprox_core::model::NamedProxyConfig {
        tuliprox_core::model::NamedProxyConfig {
            name: name.into(),
            direct: false,
            proxy: Some(tuliprox_core::model::ProxyConfig {
                url: format!("http://127.0.0.1:9{name}"),
                username: None,
                password: None,
            }),
            providers: Vec::new(),
            inputs: vec![input_name.into()],
            aliases: Vec::new(),
        }
    }

    #[test]
    fn an_auto_epg_url_uses_the_route_of_its_alias() {
        use tuliprox_core::model::{Config, ConfigInputAlias, NamedProxyConfig, ProxySelection, SourcesConfig};

        let alias = ConfigInputAlias {
            id: 2,
            name: "alias_a".intern(),
            url: "http://provider.net".to_string(),
            username: Some("sub_2".to_string()),
            password: Some("pw2".to_string()),
            priority: 0,
            max_connections: 1,
            exp_date: None,
            enabled: true,
            stalker: None,
            account_disabled_reason: None,
        };
        let input = ConfigInput {
            id: 1,
            name: "input_a".intern(),
            url: "http://provider.net".to_string(),
            username: Some("sub_1".to_string()),
            password: Some("pw1".to_string()),
            aliases: Some(vec![alias]),
            ..ConfigInput::default()
        };
        let sources = SourcesConfig { inputs: vec![Arc::new(input.clone())], ..SourcesConfig::default() };
        let input_proxy = named_proxy("vpn-a", "input_a");
        let alias_proxy = NamedProxyConfig {
            name: "vpn-b".into(),
            direct: false,
            proxy: Some(tuliprox_core::model::ProxyConfig {
                url: "http://127.0.0.1:99".to_string(),
                username: None,
                password: None,
            }),
            providers: Vec::new(),
            inputs: Vec::new(),
            aliases: vec!["alias_a".into()],
        };
        let config = Config { proxies: vec![input_proxy, alias_proxy], ..Config::default() };
        let clients = epg_clients_for(&config, &sources);
        let snapshot = clients.proxy_manager.snapshot();

        let alias_url = "http://provider.net/xmltv.php?username=sub_2&password=pw2";
        assert_eq!(
            epg_source_route(&snapshot, &input, alias_url).expect("alias route").selection,
            ProxySelection::Named("vpn-b".into()),
            "an auto EPG url of an alias must leave through the alias proxy"
        );

        let root_url = "http://provider.net/xmltv.php?username=sub_1&password=pw1";
        assert_eq!(
            epg_source_route(&snapshot, &input, root_url).expect("root route").selection,
            ProxySelection::Named("vpn-a".into()),
            "a root EPG url keeps the root route"
        );
    }

    #[tokio::test]
    async fn the_same_epg_url_through_two_proxies_has_two_download_keys() {
        let dir = tempdir().expect("temp dir");
        let input_a = xmltv_input("input-a", "https://example.com/guide.xml");
        let input_b = xmltv_input("input-b", "https://example.com/guide.xml");
        let sources = tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(input_a.clone()), Arc::new(input_b.clone())],
            ..tuliprox_core::model::SourcesConfig::default()
        };
        let config = tuliprox_core::model::Config {
            proxies: vec![named_proxy("vpn-a", "input-a"), named_proxy("vpn-b", "input-b")],
            ..tuliprox_core::model::Config::default()
        };
        let ctx = test_epg_context(dir.path()).with_http_clients(epg_clients_for(&config, &sources));

        let source_a = input_a.epg.as_ref().expect("epg").sources.first().expect("source");
        let source_b = input_b.epg.as_ref().expect("epg").sources.first().expect("source");
        let snapshot = ctx.http_clients.as_ref().expect("clients").proxy_manager.snapshot();
        let route_a = snapshot.route_for_url(&input_a, &source_a.url).expect("route a");
        let route_b = snapshot.route_for_url(&input_b, &source_b.url).expect("route b");
        assert_ne!(route_a.fingerprint, route_b.fingerprint);

        let key_a = epg_download_key(source_a, &ctx, &input_a, None, Some(&route_a));
        let key_b = epg_download_key(source_b, &ctx, &input_b, None, Some(&route_b));
        assert_ne!(key_a, key_b, "a guide fetched through another proxy is another download");

        // The same route still shares one download.
        let again_a = epg_download_key(source_a, &ctx, &input_a, None, Some(&route_a));
        assert_eq!(key_a, again_a);
    }

    #[tokio::test]
    async fn same_epg_url_across_two_inputs_downloads_once_per_run() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let body = xmltv_body("shared");
        let server = RecordingEpgServer::start(body.clone()).await;

        let mut dto_a = shared::model::ConfigInputDto {
            id: 1,
            name: "input-a".intern(),
            input_type: shared::model::InputType::Xtream,
            url: server.base_url.clone(),
            username: Some("u".to_string()),
            password: Some("p".to_string()),
            epg: Some(shared::model::EpgConfigDto {
                sources: Some(vec![shared::model::EpgSourceDto { url: "auto".to_string(), ..Default::default() }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        dto_a.prepare_epg(true, &[]).expect("prepare auto epg");
        let input_a = ConfigInput::from(&dto_a);
        let expanded_url = format!("{}/xmltv.php?username=u&password=p", server.base_url);
        let input_b = xmltv_input("input-b", &expanded_url);

        let ctx = test_epg_context(dir.path());
        let (guide_a, err_a) = get_xmltv(&ctx, &input_a, None, &storage_dir).await;
        assert!(err_a.is_empty(), "unexpected errors for input_a: {err_a:?}");
        assert!(guide_a.is_some());

        let (guide_b, err_b) = get_xmltv(&ctx, &input_b, None, &storage_dir).await;
        assert!(err_b.is_empty(), "unexpected errors for input_b: {err_b:?}");
        assert!(guide_b.is_some());

        assert_eq!(server.request_count(), 1);

        let path_a = get_input_raw_epg_file_path(&input_a.epg.as_ref().unwrap().sources[0], &input_a, &storage_dir)
            .await
            .expect("path_a");
        let path_b = get_input_raw_epg_file_path(&input_b.epg.as_ref().unwrap().sources[0], &input_b, &storage_dir)
            .await
            .expect("path_b");
        assert_ne!(path_a, path_b);
        assert!(path_a.is_file());
        assert!(path_b.is_file());
        let bytes_a = tokio::fs::read(&path_a).await.expect("read path_a");
        let bytes_b = tokio::fs::read(&path_b).await.expect("read path_b");
        assert_eq!(bytes_a, body.as_bytes());
        assert_eq!(bytes_a, bytes_b);
    }

    #[tokio::test]
    async fn different_request_headers_download_separately() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let server = RecordingEpgServer::start(xmltv_body("hdr")).await;
        let url = format!("{}/guide.xml", server.base_url);

        let mut input_a = xmltv_input("input-a", &url);
        input_a.headers.insert("X-Token".to_string(), "alpha".to_string());
        let mut input_b = xmltv_input("input-b", &url);
        input_b.headers.insert("X-Token".to_string(), "beta".to_string());

        let ctx = test_epg_context(dir.path());
        let (guide_a, err_a) = get_xmltv(&ctx, &input_a, None, &storage_dir).await;
        let (guide_b, err_b) = get_xmltv(&ctx, &input_b, None, &storage_dir).await;
        assert!(err_a.is_empty(), "{err_a:?}");
        assert!(err_b.is_empty(), "{err_b:?}");
        assert!(guide_a.is_some() && guide_b.is_some());
        assert_eq!(server.request_count(), 2);
    }

    #[tokio::test]
    async fn fresh_cache_duration_skips_download_without_populating_run_cache() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let fresh_body = xmltv_body("cached-a");
        let server_body = xmltv_body("live-b");
        let server = RecordingEpgServer::start(server_body.clone()).await;
        let url = format!("{}/guide.xml", server.base_url);

        let mut input_a = xmltv_input("input-a", &url);
        input_a.cache_duration_seconds = 3600;
        let path_a = get_input_raw_epg_file_path(&input_a.epg.as_ref().unwrap().sources[0], &input_a, &storage_dir)
            .await
            .expect("path_a");
        tokio::fs::write(&path_a, fresh_body.as_bytes()).await.expect("seed cache_a");

        let input_b = xmltv_input("input-b", &url);

        let ctx = test_epg_context(dir.path());
        let (guide_a, err_a) = get_xmltv(&ctx, &input_a, None, &storage_dir).await;
        assert!(err_a.is_empty(), "{err_a:?}");
        assert!(guide_a.is_some());
        assert_eq!(server.request_count(), 0);

        let (guide_b, err_b) = get_xmltv(&ctx, &input_b, None, &storage_dir).await;
        assert!(err_b.is_empty(), "{err_b:?}");
        assert!(guide_b.is_some());
        assert_eq!(server.request_count(), 1);

        let path_b = get_input_raw_epg_file_path(&input_b.epg.as_ref().unwrap().sources[0], &input_b, &storage_dir)
            .await
            .expect("path_b");
        assert_eq!(tokio::fs::read(&path_a).await.expect("read path_a"), fresh_body.as_bytes());
        assert_eq!(tokio::fs::read(&path_b).await.expect("read path_b"), server_body.as_bytes());
    }

    #[tokio::test]
    async fn source_cache_duration_wins_over_the_input_cache_duration() {
        for (input_seconds, source_seconds, downloads) in
            [(0, Some(3600), 0), (3600, Some(0), 1), (3600, None, 0), (0, None, 1)]
        {
            let dir = tempdir().expect("temp dir");
            let storage_dir = dir.path().to_string_lossy().into_owned();
            let server = RecordingEpgServer::start(xmltv_body("live")).await;
            let mut input = xmltv_input("input-a", &format!("{}/guide.xml", server.base_url));
            input.cache_duration_seconds = input_seconds;
            input.epg.as_mut().unwrap().sources[0].cache_duration_seconds = source_seconds;
            let path = get_input_raw_epg_file_path(&input.epg.as_ref().unwrap().sources[0], &input, &storage_dir)
                .await
                .expect("cache path");
            tokio::fs::write(&path, xmltv_body("cached").as_bytes()).await.expect("seed cache");

            let (guide, errors) = get_xmltv(&test_epg_context(dir.path()), &input, None, &storage_dir).await;

            assert!(errors.is_empty(), "{errors:?}");
            assert!(guide.is_some());
            assert_eq!(server.request_count(), downloads, "input {input_seconds}, source {source_seconds:?}");
        }
    }

    #[tokio::test]
    async fn failed_first_download_is_retried_by_second_input() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let body = xmltv_body("recovered");
        let server = RecordingEpgServer::start_with_responses(
            vec![MockEpgResponse::error("500 Internal Server Error"), MockEpgResponse::ok(body.clone())],
            body.clone(),
        )
        .await;
        let url = format!("{}/guide.xml", server.base_url);

        let input_a = xmltv_input("input-a", &url);
        let input_b = xmltv_input("input-b", &url);

        let ctx = test_epg_context(dir.path());
        let (guide_a, err_a) = get_xmltv(&ctx, &input_a, None, &storage_dir).await;
        assert!(guide_a.is_none());
        assert_eq!(err_a.len(), 1);
        assert_eq!(server.request_count(), 1);

        let (guide_b, err_b) = get_xmltv(&ctx, &input_b, None, &storage_dir).await;
        assert!(err_b.is_empty(), "{err_b:?}");
        assert!(guide_b.is_some());
        assert_eq!(server.request_count(), 2);

        let path_b = get_input_raw_epg_file_path(&input_b.epg.as_ref().unwrap().sources[0], &input_b, &storage_dir)
            .await
            .expect("path_b");
        assert_eq!(tokio::fs::read(&path_b).await.expect("read path_b"), body.as_bytes());
    }

    #[tokio::test]
    async fn parallel_acquisition_with_same_epg_url_downloads_once() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let body = xmltv_body("parallel");
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let server = RecordingEpgServer::start_with_responses(
            vec![MockEpgResponse {
                status: "200 OK",
                body: body.clone(),
                wait_for: Some(release_rx),
                entered: Some(entered_tx),
            }],
            body.clone(),
        )
        .await;
        let url = format!("{}/guide.xml", server.base_url);

        let input_a = xmltv_input("input-a", &url);
        let input_b = xmltv_input("input-b", &url);
        let ctx_a = test_epg_context(dir.path());
        let ctx_b = ctx_a.clone();

        let mut handle_a = tokio::spawn({
            let ctx_a = ctx_a.clone();
            let input_a = input_a.clone();
            let storage_dir = storage_dir.clone();
            async move { get_xmltv(&ctx_a, &input_a, None, &storage_dir).await }
        });

        // Wait until input_a has sent the single HTTP request and is inside the server handler.
        entered_rx.await.expect("input_a entered server");

        let mut handle_b = tokio::spawn({
            let ctx_b = ctx_b.clone();
            let input_b = input_b.clone();
            let storage_dir = storage_dir.clone();
            async move { get_xmltv(&ctx_b, &input_b, None, &storage_dir).await }
        });

        // input_b must block on the singleflight lock rather than issuing a second request or finishing early.
        assert!(tokio::time::timeout(std::time::Duration::from_millis(50), &mut handle_b).await.is_err());
        assert_eq!(server.request_count(), 1);

        release_tx.send(()).expect("release server response");

        let (guide_a, err_a) = (&mut handle_a).await.expect("join input_a");
        let (guide_b, err_b) = (&mut handle_b).await.expect("join input_b");
        assert!(err_a.is_empty(), "{err_a:?}");
        assert!(err_b.is_empty(), "{err_b:?}");
        assert!(guide_a.is_some() && guide_b.is_some());
        assert_eq!(server.request_count(), 1);

        let path_a = get_input_raw_epg_file_path(&input_a.epg.as_ref().unwrap().sources[0], &input_a, &storage_dir)
            .await
            .expect("path_a");
        let path_b = get_input_raw_epg_file_path(&input_b.epg.as_ref().unwrap().sources[0], &input_b, &storage_dir)
            .await
            .expect("path_b");
        assert_eq!(tokio::fs::read(&path_a).await.expect("read path_a"), body.as_bytes());
        assert_eq!(tokio::fs::read(&path_b).await.expect("read path_b"), body.as_bytes());
    }

    #[tokio::test]
    async fn copy_epg_file_atomically_replaces_existing_destination() {
        let dir = tempdir().expect("temp dir");
        let source = dir.path().join("source_epg.xml");
        let dest = dir.path().join("dest_epg.xml");
        tokio::fs::write(&source, b"fresh-epg").await.expect("write source");
        tokio::fs::write(&dest, b"stale-epg").await.expect("write stale dest");

        assert!(copy_epg_file_atomically(&source, &dest).await.expect("copy succeeds"));
        assert_eq!(tokio::fs::read(&dest).await.expect("read dest"), b"fresh-epg");
    }

    #[tokio::test]
    async fn different_ics_download_limits_download_separately() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let ics_body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:1\r\nDTSTART:20261128T120000Z\r\nDTEND:20261128T130000Z\r\nSUMMARY:Race\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let server = RecordingEpgServer::start(ics_body).await;
        let url = format!("{}/cal.ics", server.base_url);

        let mut source_a = source(EpgSourceType::Ics, &url, Some("chan.a"));
        source_a.ics = Some(tuliprox_core::model::IcsEpgSourceConfig {
            max_download_bytes: 4096,
            ..tuliprox_core::model::IcsEpgSourceConfig::default()
        });
        let mut source_b = source(EpgSourceType::Ics, &url, Some("chan.b"));
        source_b.ics = Some(tuliprox_core::model::IcsEpgSourceConfig {
            max_download_bytes: 8192,
            ..tuliprox_core::model::IcsEpgSourceConfig::default()
        });

        let input_a = ConfigInput {
            name: "input-a".intern(),
            epg: Some(EpgConfig { sources: vec![source_a], configured_sources: None, smart_match: None }),
            ..ConfigInput::default()
        };
        let input_b = ConfigInput {
            name: "input-b".intern(),
            epg: Some(EpgConfig { sources: vec![source_b], configured_sources: None, smart_match: None }),
            ..ConfigInput::default()
        };

        let ctx = test_epg_context(dir.path());
        let (_, err_a) = get_xmltv(&ctx, &input_a, None, &storage_dir).await;
        let (_, err_b) = get_xmltv(&ctx, &input_b, None, &storage_dir).await;
        assert!(err_a.is_empty(), "{err_a:?}");
        assert!(err_b.is_empty(), "{err_b:?}");
        assert_eq!(server.request_count(), 2);
    }

    #[tokio::test]
    async fn same_ics_url_with_different_channels_downloads_once() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let ics_body = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:1\r\nDTSTART:20261128T120000Z\r\nDTEND:20261128T130000Z\r\nSUMMARY:Race\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n";
        let server = RecordingEpgServer::start(ics_body).await;
        let url = format!("{}/cal.ics", server.base_url);

        let mut source_a = source(EpgSourceType::Ics, &url, Some("chan.a"));
        source_a.channel_title = Some("Channel A".intern());
        source_a.ics = Some(tuliprox_core::model::IcsEpgSourceConfig {
            max_download_bytes: 4096,
            ..tuliprox_core::model::IcsEpgSourceConfig::default()
        });
        let mut source_b = source(EpgSourceType::Ics, &url, Some("chan.b"));
        source_b.channel_title = Some("Channel B".intern());
        source_b.ics = Some(tuliprox_core::model::IcsEpgSourceConfig {
            max_download_bytes: 4096,
            ..tuliprox_core::model::IcsEpgSourceConfig::default()
        });

        let input_a = ConfigInput {
            name: "input-a".intern(),
            epg: Some(EpgConfig { sources: vec![source_a], configured_sources: None, smart_match: None }),
            ..ConfigInput::default()
        };
        let input_b = ConfigInput {
            name: "input-b".intern(),
            epg: Some(EpgConfig { sources: vec![source_b], configured_sources: None, smart_match: None }),
            ..ConfigInput::default()
        };

        let ctx = test_epg_context(dir.path());
        let (guide_a, err_a) = get_xmltv(&ctx, &input_a, None, &storage_dir).await;
        let (guide_b, err_b) = get_xmltv(&ctx, &input_b, None, &storage_dir).await;
        assert!(err_a.is_empty(), "{err_a:?}");
        assert!(err_b.is_empty(), "{err_b:?}");
        assert!(guide_a.is_some() && guide_b.is_some());
        assert_eq!(server.request_count(), 1);

        let path_a = get_input_raw_epg_file_path(&input_a.epg.as_ref().unwrap().sources[0], &input_a, &storage_dir)
            .await
            .expect("path_a");
        let path_b = get_input_raw_epg_file_path(&input_b.epg.as_ref().unwrap().sources[0], &input_b, &storage_dir)
            .await
            .expect("path_b");
        assert_ne!(path_a, path_b);
        assert!(path_a.is_file());
        assert!(path_b.is_file());
        let bytes_a = tokio::fs::read(&path_a).await.expect("read path_a");
        let bytes_b = tokio::fs::read(&path_b).await.expect("read path_b");
        assert_eq!(bytes_a, ics_body.as_bytes());
        assert_eq!(bytes_b, ics_body.as_bytes());
    }

    async fn epg_temp_files_in(directory: &Path) -> Vec<PathBuf> {
        let mut temp_files = Vec::new();
        let mut entries = tokio::fs::read_dir(directory).await.expect("read directory");
        while let Some(entry) = entries.next_entry().await.expect("read directory entry") {
            let name = entry.file_name();
            if name.to_string_lossy().starts_with(".tuliprox-epg-") {
                temp_files.push(entry.path());
            }
        }
        temp_files
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copy_fallback_failure_preserves_existing_destination() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().expect("temp dir");
        let source = dir.path().join("source_epg.xml");
        let dest = dir.path().join("dest_epg.xml");
        tokio::fs::write(&source, b"fresh-epg").await.expect("write source");
        tokio::fs::write(&dest, b"stale-epg").await.expect("write dest");
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o000)).expect("chmod source 000");

        let file_locks = FileLockManager::default();
        let result = TEST_HARD_LINK_FAILURE.scope(true, link_or_copy_epg_file(&file_locks, &source, &dest)).await;

        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).expect("restore source mode");
        assert!(result.is_err(), "expected copy fallback failure when source is unreadable");
        assert_eq!(tokio::fs::read(&dest).await.expect("existing dest stays readable"), b"stale-epg");
        assert_eq!(epg_temp_files_in(dir.path()).await, Vec::<PathBuf>::new());
    }

    #[tokio::test]
    async fn link_or_copy_replaces_existing_destination_via_link_without_temp_files() {
        let dir = tempdir().expect("temp dir");
        let source = dir.path().join("source_epg.xml");
        let dest = dir.path().join("dest_epg.xml");
        tokio::fs::write(&source, b"fresh-epg").await.expect("write source");
        tokio::fs::write(&dest, b"stale-epg").await.expect("write stale dest");

        let file_locks = FileLockManager::default();
        assert!(link_or_copy_epg_file(&file_locks, &source, &dest).await.expect("replace via link"));
        assert_eq!(tokio::fs::read(&dest).await.expect("read dest"), b"fresh-epg");
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let source_ino = tokio::fs::metadata(&source).await.expect("source meta").ino();
            let dest_ino = tokio::fs::metadata(&dest).await.expect("dest meta").ino();
            assert_eq!(dest_ino, source_ino, "dest must be hard-linked to source");
        }
        assert_eq!(epg_temp_files_in(dir.path()).await, Vec::<PathBuf>::new());

        // Replacing when dest already shares the source inode must not leave a temp hard-link behind.
        let _ = link_or_copy_epg_file(&file_locks, &source, &dest).await;
        assert_eq!(tokio::fs::read(&dest).await.expect("read dest"), b"fresh-epg");
        assert_eq!(epg_temp_files_in(dir.path()).await, Vec::<PathBuf>::new());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hit_path_link_or_copy_error_falls_back_to_download() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let body = xmltv_body("fallback");
        let server = RecordingEpgServer::start(body.clone()).await;
        let url = format!("{}/guide.xml", server.base_url);

        let input_a = xmltv_input("input-a", &url);
        let input_b = xmltv_input("input-b", &url);

        let ctx = test_epg_context(dir.path());
        let (guide_a, err_a) = get_xmltv(&ctx, &input_a, None, &storage_dir).await;
        assert!(err_a.is_empty(), "{err_a:?}");
        assert!(guide_a.is_some());
        assert_eq!(server.request_count(), 1);

        let path_a = get_input_raw_epg_file_path(&input_a.epg.as_ref().unwrap().sources[0], &input_a, &storage_dir)
            .await
            .expect("path_a");
        std::fs::set_permissions(&path_a, std::fs::Permissions::from_mode(0o000)).expect("chmod path_a 000");

        let (guide_b, err_b) = TEST_HARD_LINK_FAILURE.scope(true, get_xmltv(&ctx, &input_b, None, &storage_dir)).await;

        std::fs::set_permissions(&path_a, std::fs::Permissions::from_mode(0o600)).expect("restore path_a mode");
        assert!(err_b.is_empty(), "hit-path error must fall back to download without failing input: {err_b:?}");
        assert!(guide_b.is_some());
        assert_eq!(server.request_count(), 2);

        let path_b = get_input_raw_epg_file_path(&input_b.epg.as_ref().unwrap().sources[0], &input_b, &storage_dir)
            .await
            .expect("path_b");
        assert_eq!(tokio::fs::read(&path_b).await.expect("read path_b"), body.as_bytes());
    }

    #[tokio::test]
    async fn provider_url_and_equivalent_plain_url_produce_different_download_keys() {
        let dir = tempdir().expect("temp dir");
        let ctx = test_epg_context(dir.path());
        let provider = tuliprox_core::model::ConfigProvider::from(&shared::model::ConfigProviderDto {
            name: "cdn".into(),
            urls: vec!["http://cdn.example.com".into()],
            provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
            dns: None,
        });

        let mut provider_input = xmltv_input("provider-input", "provider://cdn/guide.xml");
        provider_input.provider_configs = Some(vec![Arc::new(provider)]);
        let plain_input = xmltv_input("plain-input", "http://cdn.example.com/guide.xml");

        let provider_key =
            epg_download_key(&provider_input.epg.as_ref().unwrap().sources[0], &ctx, &provider_input, None, None);
        let plain_key = epg_download_key(&plain_input.epg.as_ref().unwrap().sources[0], &ctx, &plain_input, None, None);
        assert_ne!(provider_key, plain_key);

        let moved = tuliprox_core::model::ConfigProvider::from(&shared::model::ConfigProviderDto {
            name: "cdn".into(),
            urls: vec!["http://other.example.com".into()],
            provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
            dns: None,
        });
        let mut reloaded_input = xmltv_input("provider-input", "provider://cdn/guide.xml");
        reloaded_input.provider_configs = Some(vec![Arc::new(moved)]);
        let reloaded_key =
            epg_download_key(&reloaded_input.epg.as_ref().unwrap().sources[0], &ctx, &reloaded_input, None, None);
        assert_ne!(provider_key, reloaded_key, "a reload that moves the provider is another download");
        let same_key =
            epg_download_key(&provider_input.epg.as_ref().unwrap().sources[0], &ctx, &provider_input, None, None);
        assert_eq!(provider_key, same_key, "an unchanged provider still shares");
    }

    #[tokio::test]
    async fn shared_persist_path_overwritten_by_different_headers_invalidates_earlier_download_cache() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let body_a = xmltv_body("content-a");
        let body_b = xmltv_body("content-b");
        let server = RecordingEpgServer::start_with_responses(
            vec![
                MockEpgResponse::ok(body_a.clone()),
                MockEpgResponse::ok(body_b.clone()),
                MockEpgResponse::ok(body_a.clone()),
            ],
            body_a.clone(),
        )
        .await;
        let url = format!("{}/guide.xml", server.base_url);

        let mut input_a = xmltv_input("input-a", &url);
        input_a.persist = Some("shared.m3u".to_string());
        input_a.headers.insert("X-Token".to_string(), "alpha".to_string());

        let mut input_b = xmltv_input("input-b", &url);
        input_b.persist = Some("shared.m3u".to_string());
        input_b.headers.insert("X-Token".to_string(), "beta".to_string());

        let mut input_c = xmltv_input("input-c", &url);
        input_c.headers.insert("X-Token".to_string(), "alpha".to_string());

        let ctx = test_epg_context(dir.path());

        let source_a = &input_a.epg.as_ref().unwrap().sources[0];
        let path_a = get_input_raw_epg_file_path(source_a, &input_a, &storage_dir).await.expect("path_a");
        let source_b = &input_b.epg.as_ref().unwrap().sources[0];
        let path_b = get_input_raw_epg_file_path(source_b, &input_b, &storage_dir).await.expect("path_b");
        let source_c = &input_c.epg.as_ref().unwrap().sources[0];
        let path_c = get_input_raw_epg_file_path(source_c, &input_c, &storage_dir).await.expect("path_c");

        assert_eq!(path_a, path_b);
        assert_ne!(path_a, path_c);

        let (guide_a, err_a) = get_xmltv(&ctx, &input_a, None, &storage_dir).await;
        assert!(err_a.is_empty(), "{err_a:?}");
        assert!(guide_a.is_some());
        assert_eq!(server.request_count(), 1);
        assert_eq!(tokio::fs::read(&path_a).await.expect("read path_a"), body_a.as_bytes());

        let (guide_b, err_b) = get_xmltv(&ctx, &input_b, None, &storage_dir).await;
        assert!(err_b.is_empty(), "{err_b:?}");
        assert!(guide_b.is_some());
        assert_eq!(server.request_count(), 2);
        assert_eq!(tokio::fs::read(&path_b).await.expect("read path_b"), body_b.as_bytes());

        let (guide_c, err_c) = get_xmltv(&ctx, &input_c, None, &storage_dir).await;
        assert!(err_c.is_empty(), "{err_c:?}");
        assert!(guide_c.is_some());

        let bytes_c = tokio::fs::read(&path_c).await.expect("read path_c");
        assert_eq!(server.request_count(), 2, "Input C reuses immutable alpha artifact");
        assert_eq!(bytes_c, body_a.as_bytes(), "Input C must receive content A");
        assert_ne!(bytes_c, body_b.as_bytes(), "Input C must never receive content B");
    }

    /// An input with the EPG sources `sport` and `news` whose files are fresh for an hour.
    fn input_with_two_named_guides(base_url: &str) -> ConfigInput {
        let mut input = xmltv_input("tv", &format!("{base_url}/sport.xml"));
        input.cache_duration_seconds = 3600;
        let epg = input.epg.as_mut().expect("epg");
        epg.sources.push(source(EpgSourceType::Xmltv, &format!("{base_url}/news.xml"), None));
        for (source, name) in epg.sources.iter_mut().zip(["sport", "news"]) {
            source.name = Some(name.intern());
        }
        input
    }

    async fn stored_guides(input: &ConfigInput, storage_dir: &str) -> Vec<String> {
        let mut bodies = Vec::new();
        for source in &input.epg.as_ref().expect("epg").sources {
            let path = stored_epg_file(source, input, storage_dir).await.expect("stored guide");
            bodies.push(tokio::fs::read_to_string(path).await.expect("read guide"));
        }
        bodies
    }

    fn refresh_of(names: Option<&[&str]>) -> std::sync::Arc<crate::processor::EpgRefresh> {
        let sources = names.map(|names| names.iter().map(ToString::to_string).collect());
        std::sync::Arc::new(crate::processor::EpgRefresh { sources })
    }

    #[tokio::test]
    async fn a_guide_refresh_downloads_only_the_named_source_and_ignores_its_cache() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let responses = ["sport-1", "news-1", "sport-2"].map(|id| MockEpgResponse::ok(xmltv_body(id))).into();
        let server = RecordingEpgServer::start_with_responses(responses, xmltv_body("unexpected")).await;
        let input = input_with_two_named_guides(&server.base_url);

        let (_, errors) = get_xmltv(&test_epg_context(dir.path()), &input, None, &storage_dir).await;
        assert!(errors.is_empty(), "{errors:?}");
        let (_, errors) = get_xmltv(&test_epg_context(dir.path()), &input, None, &storage_dir).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(server.request_count(), 2, "a normal run is answered by the cache");

        let mut refresh = test_epg_context(dir.path());
        refresh.epg_refresh = Some(refresh_of(Some(&["sport"])));
        let (guide, errors) = get_xmltv(&refresh, &input, None, &storage_dir).await;

        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(server.request_count(), 3, "only the named source is downloaded");
        assert_eq!(guide.expect("guide").get_epg_sources().len(), 2, "the other source is read from its file");
        assert_eq!(stored_guides(&input, &storage_dir).await, [xmltv_body("sport-2"), xmltv_body("news-1")]);
    }

    #[tokio::test]
    async fn a_failed_guide_refresh_keeps_the_stored_guide() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let mut responses: Vec<_> = ["sport-1", "news-1"].map(|id| MockEpgResponse::ok(xmltv_body(id))).into();
        responses.extend((0..4).map(|_| MockEpgResponse::error("404 Not Found")));
        let server = RecordingEpgServer::start_with_responses(responses, String::new()).await;
        let mut input = input_with_two_named_guides(&server.base_url);
        let (_, errors) = get_xmltv(&test_epg_context(dir.path()), &input, None, &storage_dir).await;
        assert!(errors.is_empty(), "{errors:?}");

        let mut refresh = test_epg_context(dir.path());
        refresh.epg_refresh = Some(refresh_of(None));
        let (guide, errors) = get_xmltv(&refresh, &input, None, &storage_dir).await;

        assert_eq!(errors.len(), 2, "both downloads are reported: {errors:?}");
        assert_eq!(guide.expect("guide").get_epg_sources().len(), 2);
        assert_eq!(stored_guides(&input, &storage_dir).await, [xmltv_body("sport-1"), xmltv_body("news-1")]);

        // Without a stored file the source is simply missing.
        input.name = "other".intern();
        let (guide, errors) = get_xmltv(&refresh, &input, None, &storage_dir).await;
        assert_eq!(errors.len(), 2);
        assert!(guide.is_none_or(|guide| guide.get_epg_sources().is_empty()));
    }

    struct PausedInput(&'static str);

    impl tuliprox_core::model::MaintenanceGate for PausedInput {
        fn is_in_maintenance(&self, input_name: &str) -> bool { input_name == self.0 }
    }

    /// `account` and an input with other headers that links the `auto` guide of `account`.
    fn inputs_with_a_linked_auto_guide(server: &RecordingEpgServer) -> (ConfigInput, ConfigInput) {
        let url = format!("{}/xmltv.php?username=u&password=p", server.base_url);
        let mut account = xmltv_input("account", &url);
        account.headers.insert("X-Token".to_string(), "account".to_string());
        let mut linking = xmltv_input("linking", &url);
        linking.headers.insert("X-Token".to_string(), "linking".to_string());
        for input in [&mut account, &mut linking] {
            input.enabled = true;
            input.epg.as_mut().unwrap().sources[0].account_input = Some("account".intern());
        }
        (account, linking)
    }

    #[tokio::test]
    async fn a_linked_auto_guide_is_fetched_with_the_headers_of_its_account() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let server = RecordingEpgServer::start(xmltv_body("sport-1")).await;
        let (account, linking) = inputs_with_a_linked_auto_guide(&server);
        let ctx = test_epg_context(dir.path());

        let (_, errors) = get_xmltv(&ctx, &linking, None, &storage_dir).await;
        assert_eq!(errors.len(), 1, "the account does not exist yet: {errors:?}");
        assert_eq!(server.request_count(), 0);

        ctx.config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
            inputs: vec![Arc::new(account.clone())],
            ..Default::default()
        }));
        for input in [&linking, &account] {
            let (guide, errors) = get_xmltv(&ctx, input, None, &storage_dir).await;
            assert!(errors.is_empty(), "{errors:?}");
            assert_eq!(guide.expect("guide").get_epg_sources().len(), 1);
            assert_eq!(stored_guides(input, &storage_dir).await, [xmltv_body("sport-1")]);
        }
        // Other headers would make it another download.
        assert_eq!(server.request_count(), 1);
    }

    #[tokio::test]
    async fn an_unusable_account_is_not_contacted_for_a_linked_guide() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let server = RecordingEpgServer::start(xmltv_body("sport-1")).await;
        let (account, linking) = inputs_with_a_linked_auto_guide(&server);
        let usable = account;
        let unusable = [
            ConfigInput { enabled: false, ..usable.clone() },
            ConfigInput { account_disabled: true, ..usable.clone() },
            ConfigInput { exp_date: Some(1), ..usable.clone() },
        ];
        let ctx = test_epg_context(dir.path());
        let publish = |account: &ConfigInput| {
            ctx.config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
                inputs: vec![Arc::new(account.clone())],
                ..Default::default()
            }));
        };
        for account in &unusable {
            publish(account);
            for reader in [&linking, account] {
                let (_, errors) = get_xmltv(&ctx, reader, None, &storage_dir).await;
                assert!(errors.is_empty(), "{errors:?}");
            }
        }
        assert_eq!(server.request_count(), 0);

        publish(&usable);
        let _ = get_xmltv(&ctx, &linking, None, &storage_dir).await;
        assert_eq!(server.request_count(), 1);
    }

    #[tokio::test]
    async fn an_account_in_maintenance_is_not_contacted_for_a_linked_guide() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let server = RecordingEpgServer::start(xmltv_body("sport-1")).await;
        let (account, linking) = inputs_with_a_linked_auto_guide(&server);
        let context = |is_paused: bool| {
            let mut ctx = test_epg_context(dir.path());
            ctx.config.sources.store(Arc::new(tuliprox_core::model::SourcesConfig {
                inputs: vec![Arc::new(account.clone())],
                ..Default::default()
            }));
            ctx.maintenance = is_paused.then(|| Arc::new(PausedInput("account")) as _);
            ctx
        };

        let (guide, errors) = get_xmltv(&context(true), &linking, None, &storage_dir).await;
        assert!(errors.is_empty(), "{errors:?}");
        assert!(guide.is_none_or(|guide| guide.get_epg_sources().is_empty()));
        assert_eq!(server.request_count(), 0);

        let _ = get_xmltv(&context(false), &linking, None, &storage_dir).await;
        assert_eq!(server.request_count(), 1);
        let (guide, _) = get_xmltv(&context(true), &linking, None, &storage_dir).await;
        assert_eq!(guide.expect("the stored guide").get_epg_sources().len(), 1);
        assert_eq!(server.request_count(), 1);
    }

    #[test]
    fn a_download_is_shared_only_while_it_is_recent_and_old_entries_are_dropped() {
        use crate::processor::EPG_DOWNLOAD_SHARE_WINDOW;
        use std::{
            sync::Arc,
            time::{Duration, Instant},
        };
        let dir = tempdir().expect("temp dir");
        let stale_path = dir.path().join("stale.epg");
        let fresh_path = dir.path().join("fresh.epg");
        std::fs::write(&stale_path, b"stale").expect("write stale");
        std::fs::write(&fresh_path, b"fresh").expect("write fresh");

        let old = Instant::now().checked_sub(EPG_DOWNLOAD_SHARE_WINDOW + Duration::from_secs(1)).expect("past");
        let mut recent = RecentEpgDownloads::default();
        let _ = recent.insert(Arc::from("stale"), Arc::new(EpgArtifact::new(stale_path.clone())), old);
        assert!(recent.get("stale").is_none(), "a later run fetches its own copy, never a stale one");

        let evicted = recent.insert(Arc::from("fresh"), Arc::new(EpgArtifact::new(fresh_path.clone())), Instant::now());
        assert_eq!(evicted.len(), 1, "an insert drops the entries outside the window");
        drop(evicted);
        assert!(!stale_path.exists(), "dropping expired artifact deletes its file");
        assert_eq!(
            recent.get("fresh").map(|artifact| artifact.path().to_path_buf()),
            Some(fresh_path),
            "a parallel run reuses the download"
        );
        assert_eq!(recent.entry_count(), 1);
    }

    #[tokio::test]
    async fn cache_hit_overwriting_shared_file_keeps_immutable_artifacts_for_active_runs_and_readers() {
        let dir = tempdir().expect("temp dir");
        let storage_dir = dir.path().to_string_lossy().into_owned();
        let body_a = xmltv_body("alpha-guide");
        let body_b = xmltv_body("beta-guide");
        let server = RecordingEpgServer::start_with_responses(
            vec![MockEpgResponse::ok(body_a.clone()), MockEpgResponse::ok(body_b.clone())],
            body_a.clone(),
        )
        .await;
        let url = format!("{}/guide.xml", server.base_url);

        let mut p_alpha = xmltv_input("input-p", &url);
        p_alpha.persist = Some("p.m3u".to_string());
        p_alpha.headers.insert("X-Token".to_string(), "alpha".to_string());

        let mut q_beta = xmltv_input("input-q", &url);
        q_beta.persist = Some("q.m3u".to_string());
        q_beta.headers.insert("X-Token".to_string(), "beta".to_string());

        let mut p_beta = xmltv_input("input-p", &url);
        p_beta.persist = Some("p.m3u".to_string());
        p_beta.headers.insert("X-Token".to_string(), "beta".to_string());

        let mut r_alpha = xmltv_input("input-r", &url);
        r_alpha.persist = Some("r.m3u".to_string());
        r_alpha.headers.insert("X-Token".to_string(), "alpha".to_string());

        // Run A: alpha -> P (downloads body_a into path_p and keeps artifact_alpha in run_a).
        let run_a = test_epg_context(dir.path());
        let (guide_1, err_1) = get_xmltv(&run_a, &p_alpha, None, &storage_dir).await;
        assert!(err_1.is_empty() && guide_1.is_some());
        assert_eq!(server.request_count(), 1);

        // Pin an already-looked-up artifact handle as a concurrent reader would before releasing the map lock.
        let alpha_key = epg_download_key(&p_alpha.epg.as_ref().unwrap().sources[0], &run_a, &p_alpha, None, None);
        let pinned_reader_artifact = run_a.epg_downloads.lock().await.get(&alpha_key).cloned().expect("alpha artifact");

        // Run B1: beta -> Q (downloads body_b into path_q).
        let (guide_2, err_2) = get_xmltv(&test_epg_context(dir.path()), &q_beta, None, &storage_dir).await;
        assert!(err_2.is_empty() && guide_2.is_some());
        assert_eq!(server.request_count(), 2);

        // Run B2: beta -> P (cache hit on Q replaces path_p with body_b).
        let (guide_3, err_3) = get_xmltv(&test_epg_context(dir.path()), &p_beta, None, &storage_dir).await;
        assert!(err_3.is_empty() && guide_3.is_some());
        assert_eq!(server.request_count(), 2);

        // Even after path_p holds beta, Run A reusing alpha for input R gets body_a, never body_b.
        let (guide_4, err_4) = get_xmltv(&run_a, &r_alpha, None, &storage_dir).await;
        assert!(err_4.is_empty() && guide_4.is_some());
        assert_eq!(server.request_count(), 2);

        let path_r = get_input_raw_epg_file_path(&r_alpha.epg.as_ref().unwrap().sources[0], &r_alpha, &storage_dir)
            .await
            .expect("path_r");
        assert_eq!(tokio::fs::read(&path_r).await.expect("read path_r"), body_a.as_bytes());

        // Even if the shared cache entry is replaced/evicted while a reader holds `pinned_reader_artifact`,
        // the artifact stays readable until that reader drops it.
        let evicted = RecentEpgDownloads::shared().lock().await.insert(
            Arc::clone(&alpha_key),
            Arc::new(EpgArtifact::new(dir.path().join("replacement.epg"))),
            std::time::Instant::now(),
        );
        drop(evicted);
        let reader_dest = dir.path().join("pinned-dest.xml");
        assert!(link_or_copy_epg_file(&run_a.config.file_locks, pinned_reader_artifact.path(), &reader_dest)
            .await
            .expect("copy pinned"));
        assert_eq!(tokio::fs::read(&reader_dest).await.expect("read pinned"), body_a.as_bytes());
    }

    #[tokio::test]
    async fn leftover_epg_artifacts_of_another_process_are_pruned_and_own_ones_kept() {
        let dir = tempdir().expect("temp dir");
        let own_prefix = format!("pid-{}-", std::process::id());
        let own = dir.path().join(format!("{own_prefix}1.epg"));
        let foreign = dir.path().join("pid-0-7.epg");
        let live_foreign = dir.path().join("pid-0-8.epg");
        let unrelated = dir.path().join("notes.txt");
        for path in [&own, &foreign, &live_foreign, &unrelated] {
            std::fs::write(path, b"x").expect("write");
        }
        let day_ago = std::time::SystemTime::now() - FOREIGN_EPG_ARTIFACT_AGE - std::time::Duration::from_secs(60);
        for path in [&own, &foreign, &unrelated] {
            std::fs::File::options().write(true).open(path).expect("open").set_modified(day_ago).expect("mtime");
        }
        prune_foreign_epg_artifacts(dir.path(), &own_prefix).await;
        assert!(own.exists(), "this process still holds its artifact");
        assert!(!foreign.exists(), "a crashed process left this one behind");
        assert!(live_foreign.exists(), "a recent artifact may belong to another live process");
        assert!(unrelated.exists(), "only artifacts are removed");
    }

    #[tokio::test]
    async fn get_xmltv_skips_generated_sources_without_downloading() {
        let dir = tempdir().expect("temp dir");
        let ctx = test_epg_context(dir.path());
        let mut gen_source = source(EpgSourceType::Generated, "", None);
        gen_source.name = Some("events".intern());
        let input = ConfigInput {
            name: "prov".intern(),
            epg: Some(EpgConfig { configured_sources: None, sources: vec![gen_source], smart_match: None }),
            ..ConfigInput::default()
        };

        let (guide, errors) = get_xmltv(&ctx, &input, None, dir.path().to_string_lossy().as_ref()).await;
        assert!(guide.is_none());
        assert!(errors.is_empty());
    }
}
