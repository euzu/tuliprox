//! Stalker/Ministra playlist processor.
//!
//! Orchestrates Stalker authentication, resumable catalog refresh and B+Tree persistence. The
//! processor is the single entry point the playlist dispatcher uses for `InputType::Stalker`
//! — mirror of `xtream::download_xtream_playlist`.
//!
//! Reverse-proxy re-resolve (when a 4xx upstream error is observed) is implemented in the
//! HLS/Xtream endpoints and reaches back into the API client via the helper
//! [`tuliprox_iptv::stalker::client::StalkerApiClient::create_link`].

#![allow(clippy::too_many_lines, clippy::needless_pass_by_value)]

use super::stalker_refresh::{advance_stalker_refresh, StalkerRefreshMode, StalkerRefreshOutcome, StalkerRefreshPlan};
use log::{info, warn};
use lru::LruCache;
use parking_lot::Mutex;
use shared::{
    error::TuliproxError,
    model::{
        stalker::{StalkerPlaybackMode, StalkerStreamKind},
        stalker_item::StalkerPlaylistItem,
        PlaylistGroup, PlaylistItem, UpdateQualityPolicy,
    },
    utils::{sanitize_sensitive_info, Internable},
};
use std::{
    borrow::Cow,
    collections::HashMap,
    num::NonZeroUsize,
    sync::{Arc, LazyLock, Weak},
    time::{Duration, Instant},
};
use tuliprox_core::model::{
    AppConfig, Config, ConfigInput, ConfigInputFlags, ProxyManager, ProxySelection, StalkerInputConfig,
};
use tuliprox_iptv::{
    provider::PlaylistFetch,
    stalker::{
        client::StalkerApiClient,
        error::{safe_stalker_url, StalkerError},
        parser,
    },
};
use tuliprox_repository::{
    stalker_generation_repository::{load_active_manifest, load_checkpoint, readable_active_manifest},
    stalker_repository::{ensure_stalker_storage_path, load_stalker_items_at, read_stalker_item_at},
};

/// Cluster selector used by the Stalker processor. Mirrors the Xtream cluster split
/// (Live/Video/Series) but uses Stalker-native kind names.
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum StalkerCluster {
    Live,
    Vod,
    Series,
}

fn raw_group_catalog_storage_path(stalker_storage_path: &std::path::Path) -> &std::path::Path {
    stalker_storage_path.parent().unwrap_or(stalker_storage_path)
}

const DEFAULT_STALKER_CLUSTERS: [StalkerCluster; 3] =
    [StalkerCluster::Live, StalkerCluster::Vod, StalkerCluster::Series];

static RUNTIME_STALKER_CLIENTS: LazyLock<Mutex<LruCache<String, Arc<StalkerApiClient>>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(64).unwrap_or(NonZeroUsize::MIN))));

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct RuntimeLinkKey {
    fingerprint: u64,
    generation: u64,
    provider_id: u32,
    kind: StalkerStreamKind,
}

struct RuntimeLink {
    url: Arc<str>,
    expires_at: Instant,
}

static RUNTIME_STALKER_LINKS: LazyLock<Mutex<LruCache<RuntimeLinkKey, RuntimeLink>>> =
    LazyLock::new(|| Mutex::new(LruCache::new(NonZeroUsize::new(4096).unwrap_or(NonZeroUsize::MIN))));

static STALKER_REFRESH_LOCKS: LazyLock<tokio::sync::Mutex<HashMap<Arc<str>, Weak<tokio::sync::Semaphore>>>> =
    LazyLock::new(|| tokio::sync::Mutex::new(HashMap::new()));

async fn try_acquire_stalker_refresh(input_name: &Arc<str>) -> Option<tokio::sync::OwnedSemaphorePermit> {
    let semaphore = {
        let mut locks = STALKER_REFRESH_LOCKS.lock().await;
        let semaphore = locks.get(input_name).and_then(Weak::upgrade).unwrap_or_else(|| {
            let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
            locks.insert(Arc::clone(input_name), Arc::downgrade(&semaphore));
            semaphore
        });
        locks.retain(|_, lock| lock.strong_count() > 0);
        semaphore
    };
    semaphore.try_acquire_owned().ok()
}

fn stalker_refresh_busy_fetch(input_name: &str, persisted: bool, quality_policy: UpdateQualityPolicy) -> PlaylistFetch {
    if matches!(quality_policy, UpdateQualityPolicy::Bypass) {
        PlaylistFetch::failed(TuliproxError::ProviderConnection(format!(
            "Stalker refresh for input '{input_name}' is busy; retry the forced update"
        )))
        .persisted(persisted)
    } else {
        PlaylistFetch::nothing_to_do().persisted(persisted).partial(true)
    }
}

fn failed_stalker_acquisition(error: TuliproxError, clusters: &[StalkerCluster]) -> PlaylistFetch {
    PlaylistFetch {
        failed_clusters: clusters.iter().copied().map(xtream_cluster).collect(),
        ..PlaylistFetch::failed(error)
    }
}

fn cached_resolved_link(key: RuntimeLinkKey, force_refresh: bool) -> Option<Arc<str>> {
    let mut cache = RUNTIME_STALKER_LINKS.lock();
    let expired = cache.peek(&key).is_some_and(|entry| entry.expires_at <= Instant::now());
    if force_refresh || expired {
        cache.pop(&key);
        return None;
    }
    cache.get(&key).map(|entry| Arc::clone(&entry.url))
}

fn cache_resolved_link(key: RuntimeLinkKey, url: Arc<str>) {
    RUNTIME_STALKER_LINKS.lock().put(key, RuntimeLink { url, expires_at: Instant::now() + Duration::from_secs(45) });
}

/// Top-level orchestrator. Mirrors the `download_xtream_playlist` signature so the
/// dispatcher can swap the call in place.
#[allow(clippy::too_many_lines)]
#[allow(clippy::too_many_arguments)]
pub async fn download_stalker_playlist(
    app_config: &Arc<AppConfig>,
    client: &reqwest::Client,
    proxies: Option<&ProxyManager>,
    input: &ConfigInput,
    clusters: Option<&[StalkerCluster]>,
    refresh_mode: StalkerRefreshMode,
    materialize_active: bool,
    quality_policy: UpdateQualityPolicy,
) -> PlaylistFetch {
    let stalker_cfg = match input.stalker.as_ref() {
        Some(cfg) => cfg.clone(),
        None => {
            return PlaylistFetch::failed(TuliproxError::ConfigInput(format!(
                "Stalker input '{}' has no stalker configuration block",
                input.name
            )));
        }
    };

    let skip_clusters = skip_clusters_for(input);
    let resolved_clusters: Vec<StalkerCluster> = clusters
        .map_or_else(|| DEFAULT_STALKER_CLUSTERS.to_vec(), <[StalkerCluster]>::to_vec)
        .into_iter()
        .filter(|c| !skip_clusters.contains(c))
        .collect();

    if resolved_clusters.is_empty() {
        info!("Stalker input '{}' has all clusters skipped", input.name);
        return PlaylistFetch::nothing_to_do();
    }
    let refresh_plan = StalkerRefreshPlan::requested(input, &resolved_clusters, quality_policy);

    let portal_url = match resolve_stalker_portal_url(input) {
        Ok(url) => url,
        Err(err) => return failed_stalker_acquisition(err, &resolved_clusters),
    };

    let identity_fingerprint = stalker_identity_fingerprint(&portal_url, &stalker_cfg);
    let proxy_fingerprint = proxy_cache_fingerprint(&app_config.config.load(), proxies, input, None);
    let api_client = match cached_runtime_stalker_client(client, portal_url, &stalker_cfg, &proxy_fingerprint) {
        Ok(client) => client,
        Err(err) => {
            return failed_stalker_acquisition(
                TuliproxError::ConfigInput(format!("failed to build Stalker client for input '{}': {err}", input.name)),
                &resolved_clusters,
            );
        }
    };

    let storage_path = match ensure_stalker_storage_path(app_config, &input.name).await {
        Ok(p) => p,
        Err(err) => {
            return failed_stalker_acquisition(
                TuliproxError::Io(format!("could not prepare Stalker storage for input '{}': {err}", input.name)),
                &resolved_clusters,
            );
        }
    };
    let catalog_storage_path = raw_group_catalog_storage_path(&storage_path);

    let outcome = if let Some(_refresh_permit) = try_acquire_stalker_refresh(&input.name).await {
        let handshake = match api_client.handshake().await {
            Ok(handshake) => handshake,
            Err(err) => {
                return failed_stalker_acquisition(
                    TuliproxError::ProviderConnection(format!(
                        "Stalker handshake for input '{}' failed: {err}",
                        input.name
                    )),
                    &resolved_clusters,
                );
            }
        };
        loop {
            let refresh = advance_stalker_refresh(
                app_config,
                api_client.as_ref(),
                &handshake,
                refresh_plan,
                &storage_path,
                identity_fingerprint,
                refresh_mode.budget(),
            );
            let result = if refresh_mode == StalkerRefreshMode::ServerSlice {
                if let Ok(result) = tokio::time::timeout(Duration::from_mins(45), refresh).await {
                    result
                } else {
                    let checkpoint = match load_checkpoint(&storage_path, identity_fingerprint).await {
                        Ok(checkpoint) => checkpoint,
                        Err(err) => return PlaylistFetch::failed(err),
                    };
                    break StalkerRefreshOutcome::Yielded {
                        phase: checkpoint.as_ref().map_or(
                            tuliprox_repository::stalker_generation_repository::StalkerRefreshPhase::LiveBulk,
                            |state| state.phase.clone(),
                        ),
                        processed: checkpoint.as_ref().map_or(0, |state| state.processed),
                        skipped: checkpoint.as_ref().map_or(0, |state| state.skipped_count),
                        error: None,
                    };
                }
            } else {
                refresh.await
            };
            match result {
                Ok(StalkerRefreshOutcome::Yielded { error: None, .. })
                    if refresh_mode == StalkerRefreshMode::Complete => {}
                Ok(StalkerRefreshOutcome::Yielded { .. }) if refresh_mode == StalkerRefreshMode::Parallel => {
                    tokio::task::yield_now().await;
                }
                Ok(outcome) => break outcome,
                Err(err) => return PlaylistFetch::failed(err),
            }
        }
    } else {
        return stalker_refresh_busy_fetch(&input.name, app_config.config.load().disk_based_processing, quality_policy);
    };

    let yielded = matches!(&outcome, StalkerRefreshOutcome::Yielded { .. });
    let terminal = matches!(&outcome, StalkerRefreshOutcome::Terminal(_));
    let mut errors = Vec::new();
    let mut completed_clusters = Vec::new();
    let mut quality_acceptances = Vec::new();
    let mut quality_rejections = Vec::new();
    let mut force_updates = Vec::new();
    match outcome {
        StalkerRefreshOutcome::Complete {
            completed_clusters: completed,
            quality_acceptances: completed_acceptances,
            quality_rejections: completed_rejections,
            force_updates: completed_force_updates,
        } => {
            completed_clusters = completed;
            quality_acceptances = completed_acceptances;
            quality_rejections = completed_rejections;
            force_updates = completed_force_updates;
        }
        StalkerRefreshOutcome::Failed {
            completed_clusters: completed,
            quality_acceptances: completed_acceptances,
            quality_rejections: completed_rejections,
            force_updates: completed_force_updates,
            error,
        } => {
            return PlaylistFetch::failed(error)
                .persisted(!completed.is_empty())
                .with_completed_clusters(completed)
                .with_quality_acceptances(completed_acceptances)
                .with_quality_rejections(completed_rejections)
                .with_force_updates(completed_force_updates);
        }
        StalkerRefreshOutcome::Yielded { phase, processed, skipped, error } => {
            info!(
                "Stalker input '{}' yielded in phase {phase:?} after {processed} records ({skipped} skipped)",
                input.name
            );
            if let Some(error) = error {
                warn!("Stalker input '{}': resumable refresh paused after error: {error}", input.name);
            }
        }
        StalkerRefreshOutcome::Terminal(error) => errors.push(error),
    }

    let manifest = match load_active_manifest(&storage_path, identity_fingerprint).await {
        Ok(manifest) => manifest,
        Err(err) => {
            errors.push(err);
            return PlaylistFetch::groups(Vec::new())
                .with_errors(errors)
                .with_completed_clusters(completed_clusters)
                .with_quality_acceptances(quality_acceptances)
                .with_quality_rejections(quality_rejections)
                .with_force_updates(force_updates)
                .partial(yielded);
        }
    };
    if terminal {
        if let Err(err) =
            tuliprox_repository::stalker_generation_repository::cleanup_obsolete_generations(&storage_path, &manifest)
                .await
        {
            errors.push(err);
        }
    }
    let use_disk_based_processing = app_config.config.load().disk_based_processing;
    if !materialize_active {
        return PlaylistFetch::groups(Vec::new())
            .with_errors(errors)
            .with_completed_clusters(completed_clusters)
            .with_quality_acceptances(quality_acceptances)
            .with_quality_rejections(quality_rejections)
            .with_force_updates(force_updates)
            .persisted(use_disk_based_processing)
            .partial(yielded);
    }
    let mut groups = Vec::new();
    let mut counts = [0_usize; 3];
    for cluster in resolved_clusters {
        let items_result = match cluster {
            StalkerCluster::Live => match manifest.live.as_ref() {
                Some(files) => load_stalker_items_at(app_config, &files.data).await,
                None => Ok(Vec::new()),
            },
            StalkerCluster::Vod => match manifest.vod.as_ref() {
                Some(files) => load_stalker_items_at(app_config, &files.data).await,
                None => Ok(Vec::new()),
            },
            StalkerCluster::Series => match manifest.series.as_ref() {
                Some(files) => {
                    match (
                        load_stalker_items_at(app_config, &files.roots).await,
                        load_stalker_items_at(app_config, &files.episodes).await,
                    ) {
                        (Ok(mut roots), Ok(episodes)) => {
                            roots.extend(episodes);
                            Ok(roots)
                        }
                        (Err(err), _) | (_, Err(err)) => Err(err),
                    }
                }
                None => Ok(Vec::new()),
            },
        };
        match items_result {
            Ok(items) => {
                counts[cluster as usize] = items.len();
                let cluster_groups = groups_for_cluster(items, cluster, &input.name);
                let group_titles = cluster_groups.iter().map(|g| g.title.to_string()).collect::<Vec<String>>();
                let xc = xtream_cluster(cluster);
                if let Err(publish_err) = tuliprox_repository::publish_raw_group_catalog(
                    catalog_storage_path,
                    &input.name,
                    xc,
                    group_titles,
                    &app_config.file_locks,
                )
                .await
                {
                    warn!(
                        "Failed to publish raw group catalog for stalker input '{}' cluster {xc:?}: {publish_err}",
                        input.name
                    );
                }
                groups.extend(cluster_groups);
            }
            Err(err) => errors.push(err),
        }
    }
    parser::log_stalker_download_summary(&input.name, counts[0], counts[1], counts[2]);
    PlaylistFetch::groups(groups)
        .with_errors(errors)
        .with_completed_clusters(completed_clusters)
        .with_quality_acceptances(quality_acceptances)
        .with_quality_rejections(quality_rejections)
        .with_force_updates(force_updates)
        .persisted(use_disk_based_processing)
        .partial(yielded)
}

/// Resolve a per-input portal URL using the standard `provider://` resolution pipeline.
fn resolve_stalker_portal_url(input: &ConfigInput) -> Result<String, TuliproxError> {
    let url = input.url.as_str();
    if url.trim().is_empty() {
        return Err(TuliproxError::ConfigInput(format!("Stalker input '{}' has no URL configured", input.name)));
    }
    input.resolve_url(url).map(Cow::into_owned)
}

fn skip_clusters_for(input: &ConfigInput) -> Vec<StalkerCluster> {
    let mut out = Vec::new();
    if input.has_flag(ConfigInputFlags::SkipLive) {
        out.push(StalkerCluster::Live);
    }
    if input.has_flag(ConfigInputFlags::SkipVod) {
        out.push(StalkerCluster::Vod);
    }
    if input.has_flag(ConfigInputFlags::SkipSeries) {
        out.push(StalkerCluster::Series);
    }
    out
}

/// Convert the items of one cluster into per-category `PlaylistGroup`s,
/// mirroring the Xtream pipeline and the disk-based source: items are grouped
/// by their portal category id (falling back to a cluster default title for
/// items without a category) instead of collapsing the whole cluster into a
/// single group.
fn groups_for_cluster(
    items: Vec<StalkerPlaylistItem>,
    cluster: StalkerCluster,
    input_name: &str,
) -> Vec<PlaylistGroup> {
    let xtream_cluster = xtream_cluster(cluster);
    let mut groups_map: indexmap::IndexMap<u32, PlaylistGroup> = indexmap::IndexMap::new();
    for item in items {
        let category_id = item.category_id;
        let pli = PlaylistItem::from_stalker(&item, input_name);
        let group = groups_map.entry(category_id).or_insert_with(|| PlaylistGroup {
            id: category_id,
            title: Arc::clone(&pli.header.group),
            channels: Vec::new(),
            xtream_cluster,
        });
        group.channels.push(pli);
    }
    groups_map.into_values().collect()
}

const fn xtream_cluster(cluster: StalkerCluster) -> shared::model::XtreamCluster {
    match cluster {
        StalkerCluster::Live => shared::model::XtreamCluster::Live,
        StalkerCluster::Vod => shared::model::XtreamCluster::Video,
        StalkerCluster::Series => shared::model::XtreamCluster::Series,
    }
}

/// Map a Stalker failure onto the workspace error type, keeping its classification.
///
/// Flattening everything to `ProviderConnection` read as "the network had a bad moment",
/// so a misconfigured portal URL and a rejected password were both reported as connection
/// trouble - and both counted as worth retrying.
fn stalker_err_to_repo(err: StalkerError) -> TuliproxError { tuliprox_iptv::error::stalker_error_to_tuliprox(&err) }

fn proxy_cache_fingerprint(
    config: &Config,
    proxies: Option<&ProxyManager>,
    input: &ConfigInput,
    account_name: Option<&str>,
) -> String {
    let selection = proxies.map_or(ProxySelection::Default, |proxies| proxies.resolve_account(input, account_name));
    match config.resolve_proxy(&selection) {
        Ok(tuliprox_core::model::ResolvedProxy::Proxy(proxy)) => shared::utils::short_hash(&format!(
            "proxy:{}\n{}\n{}",
            proxy.url,
            proxy.username.as_deref().unwrap_or_default(),
            proxy.password.as_deref().unwrap_or_default(),
        )),
        Ok(tuliprox_core::model::ResolvedProxy::Default) => "default".to_string(),
        Ok(tuliprox_core::model::ResolvedProxy::Direct) => "direct".to_string(),
        Err(_) => format!("missing:{selection:?}"),
    }
}

/// Cache key for the runtime client map. Built from explicit, non-secret
/// fields — `StalkerInputConfig` carries the portal account credentials, so
/// formatting the whole config with `{:?}` would leak username and password
/// into a long-lived in-memory map key. Credentials and outgoing proxy still
/// differentiate the key, but only as non-reversible short hashes.
fn runtime_client_cache_key(portal_url: &str, cfg: &StalkerInputConfig, proxy_fingerprint: &str) -> String {
    format!("{portal_url}|{:016x}|{proxy_fingerprint}", cfg.identity_fingerprint(portal_url))
}

pub fn stalker_identity_fingerprint(portal_url: &str, cfg: &StalkerInputConfig) -> u64 {
    cfg.identity_fingerprint(portal_url)
}

fn cached_runtime_stalker_client(
    http_client: &reqwest::Client,
    portal_url: String,
    cfg: &StalkerInputConfig,
    proxy_fingerprint: &str,
) -> Result<Arc<StalkerApiClient>, TuliproxError> {
    let key = runtime_client_cache_key(&portal_url, cfg, proxy_fingerprint);
    if let Some(client) = RUNTIME_STALKER_CLIENTS.lock().get(&key).cloned() {
        return Ok(client);
    }

    let client =
        Arc::new(StalkerApiClient::new(http_client.clone(), portal_url, cfg.clone()).map_err(stalker_err_to_repo)?);
    RUNTIME_STALKER_CLIENTS.lock().put(key, Arc::clone(&client));
    Ok(client)
}

/// Portal commands a Stalker item can be resolved with, most specific first.
///
/// The persisted playback descriptor is authoritative. When it is absent or holds no usable
/// command, the item's raw `cmd` column is still enough to call `create_link`, so an item is
/// not declared unplayable while its stored command would have resolved.
pub(crate) fn playback_candidates(item: &StalkerPlaylistItem) -> Vec<(&str, StalkerPlaybackMode)> {
    let mut candidates: Vec<(&str, StalkerPlaybackMode)> = item
        .playback_descriptor
        .as_ref()
        .map(|descriptor| {
            descriptor
                .candidates
                .iter()
                .filter(|candidate| !candidate.cmd.trim().is_empty())
                .map(|candidate| (candidate.cmd.as_str(), candidate.playback_mode))
                .collect()
        })
        .unwrap_or_default();
    if candidates.is_empty() && !item.cmd.trim().is_empty() {
        let primary_mode = item
            .playback_descriptor
            .as_ref()
            .map_or(StalkerPlaybackMode::DirectUrl, |descriptor| descriptor.primary_mode);
        candidates.push((item.cmd.as_ref(), primary_mode));
    }
    candidates
}

/// The input itself when `account_name` is its name, else the alias of that name with its effective config.
fn stalker_account<'a>(input: &'a ConfigInput, account_name: &str) -> Option<Cow<'a, ConfigInput>> {
    if input.name.as_ref() == account_name {
        return Some(Cow::Borrowed(input));
    }
    input.alias_by_name(account_name).map(|alias| Cow::Owned(input.as_input(alias)))
}

/// Why a Stalker link resolution produced no URL.
///
/// The two halves are kept apart because they answer different questions: a lookup failure is a
/// configuration or storage problem, while a portal failure is the portal's own answer, and only the
/// latter can be an auth or rate refusal.
#[derive(Debug)]
pub enum StalkerLinkFailure {
    /// Config, storage or read failure on our side.
    Lookup(TuliproxError),
    /// The handshake failed. Playback surfaces this as an error rather than as "no URL".
    Handshake(StalkerError),
    /// Every command candidate failed. Playback logs the portal's answer and reports "no URL".
    Commands(StalkerError),
}

/// Resolves a playable URL for `account_name` (the input itself or one of its aliases).
/// The catalog is shared and always read through `input`; portal client and link cache use the account.
#[allow(clippy::too_many_arguments)]
pub async fn re_resolve_stalker_url(
    app_config: &Arc<AppConfig>,
    http_client: &reqwest::Client,
    proxies: Option<&ProxyManager>,
    input: &ConfigInput,
    account_name: &str,
    provider_id: u32,
    kind: StalkerStreamKind,
    force_refresh: bool,
) -> Result<Option<Arc<str>>, TuliproxError> {
    match resolve_stalker_link(app_config, http_client, proxies, input, account_name, provider_id, kind, force_refresh)
        .await
    {
        Ok(url) => Ok(url),
        Err(StalkerLinkFailure::Lookup(err)) => Err(err),
        Err(StalkerLinkFailure::Handshake(err)) => Err(stalker_err_to_repo(err)),
        Err(StalkerLinkFailure::Commands(err)) => {
            // Playback failing silently is what makes a portal refusal indistinguishable from a
            // missing catalog; the reason belongs in the operator's log.
            warn!(
                "Stalker runtime re-resolve failed for stream_id={provider_id}; invalidating stale stream_url (last portal error: {})",
                sanitize_sensitive_info(&err.to_string())
            );
            Ok(None)
        }
    }
}

/// One `create_link` resolution through the input's account, shared by playback and by the container
/// extension sampler: account selection, the per-account client cache and the runtime link cache.
#[derive(Clone, Copy)]
struct StalkerLinkOptions {
    force_refresh: bool,
    allow_retries: bool,
}

#[allow(clippy::too_many_arguments)]
async fn resolve_stalker_link(
    app_config: &Arc<AppConfig>,
    http_client: &reqwest::Client,
    proxies: Option<&ProxyManager>,
    input: &ConfigInput,
    account_name: &str,
    provider_id: u32,
    kind: StalkerStreamKind,
    force_refresh: bool,
) -> Result<Option<Arc<str>>, StalkerLinkFailure> {
    resolve_stalker_link_inner(
        app_config,
        http_client,
        proxies,
        input,
        account_name,
        provider_id,
        kind,
        StalkerLinkOptions { force_refresh, allow_retries: true },
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn resolve_stalker_link_inner(
    app_config: &Arc<AppConfig>,
    http_client: &reqwest::Client,
    proxies: Option<&ProxyManager>,
    input: &ConfigInput,
    account_name: &str,
    provider_id: u32,
    kind: StalkerStreamKind,
    link_options: StalkerLinkOptions,
) -> Result<Option<Arc<str>>, StalkerLinkFailure> {
    if provider_id == 0 {
        return Ok(None);
    }
    let stalker_cfg = input.stalker.as_ref().ok_or_else(|| {
        StalkerLinkFailure::Lookup(TuliproxError::ConfigInput(format!(
            "Stalker input '{}' has no stalker configuration block",
            input.name
        )))
    })?;
    let portal_url = resolve_stalker_portal_url(input).map_err(StalkerLinkFailure::Lookup)?;
    let identity_fingerprint = stalker_cfg.identity_fingerprint(&portal_url);
    let storage_path =
        ensure_stalker_storage_path(app_config, &input.name).await.map_err(StalkerLinkFailure::Lookup)?;
    // Read-only manifest lookup: a playback request must never start (or destroy) a refresh.
    let (manifest, published) =
        readable_active_manifest(&storage_path, identity_fingerprint).await.map_err(StalkerLinkFailure::Lookup)?;
    if !published {
        warn!(
            "Stalker playback resolution for input '{}' found no published catalog for the configured portal identity; run a playlist update for this input",
            input.name
        );
        return Ok(None);
    }
    let generation_and_path = match kind {
        StalkerStreamKind::Live | StalkerStreamKind::Archive => {
            manifest.live.as_ref().map(|files| (files.generation, &files.data))
        }
        StalkerStreamKind::Movie => manifest.vod.as_ref().map(|files| (files.generation, &files.data)),
        StalkerStreamKind::Episode => manifest.series.as_ref().map(|files| (files.generation, &files.episodes)),
    };
    let Some((generation, item_path)) = generation_and_path else {
        warn!(
            "Stalker playback resolution for input '{}' has no published {kind:?} catalog; run a playlist update with that cluster enabled",
            input.name
        );
        return Ok(None);
    };
    let Some(account) = stalker_account(input, account_name) else {
        warn!("Stalker playback resolution for input '{}' found no account '{account_name}'", input.name);
        return Ok(None);
    };
    let account_cfg = account.stalker.as_ref().ok_or_else(|| {
        StalkerLinkFailure::Lookup(TuliproxError::ConfigInput(format!(
            "Stalker account '{}' has no stalker configuration block",
            account.name
        )))
    })?;
    let account_portal_url = resolve_stalker_portal_url(&account).map_err(StalkerLinkFailure::Lookup)?;
    let link_key = RuntimeLinkKey {
        fingerprint: account_cfg.identity_fingerprint(&account_portal_url),
        generation,
        provider_id,
        kind,
    };
    if let Some(url) = cached_resolved_link(link_key, link_options.force_refresh) {
        return Ok(Some(url));
    }
    let Some(item) =
        read_stalker_item_at(app_config, item_path, provider_id).await.map_err(StalkerLinkFailure::Lookup)?
    else {
        warn!(
            "Stalker playback resolution for input '{}' found no {kind:?} item with provider id {provider_id} in generation {generation}",
            input.name
        );
        return Ok(None);
    };
    // The descriptor is the canonical candidate list; the raw `cmd` column is the fallback for
    // rows that carry no usable descriptor (older generations, partially written selections).
    let candidates = playback_candidates(&item);
    if candidates.is_empty() {
        warn!(
            "Stalker runtime re-resolve skipped: stream_id={} ({}) has neither a playback descriptor candidate nor a stored cmd",
            item.stream_id, item.name
        );
        return Ok(None);
    }
    let proxy_fingerprint = proxy_cache_fingerprint(&app_config.config.load(), proxies, input, Some(account_name));
    let api_client = cached_runtime_stalker_client(http_client, account_portal_url, account_cfg, &proxy_fingerprint)
        .map_err(StalkerLinkFailure::Lookup)?;
    let series_number = (kind == StalkerStreamKind::Episode).then_some(item.number);

    let mut last_error: Option<StalkerError> = None;
    for (cmd, mode) in &candidates {
        let handshake = api_client.handshake().await.map_err(StalkerLinkFailure::Handshake)?;
        let result = if link_options.allow_retries {
            api_client.create_link(&handshake, kind, *mode, cmd, series_number, None, None).await
        } else {
            api_client.create_link_without_retry(&handshake, kind, *mode, cmd, series_number, None, None).await
        };
        match result {
            Ok(resolved) => {
                let url = Internable::intern(resolved.stream_url);
                cache_resolved_link(link_key, Arc::clone(&url));
                return Ok(Some(url));
            }
            Err(err) => {
                // Playback failing silently is what makes a portal refusal indistinguishable
                // from a missing catalog; the reason belongs in the operator's log.
                warn!(
                    "Stalker create_link failed for input '{}' stream_id={} ({}) mode={mode:?}: {}",
                    input.name,
                    item.stream_id,
                    item.name,
                    sanitize_sensitive_info(&err.to_string())
                );
                let stop_candidates = err.is_rate_or_auth_refusal();
                last_error = Some(err);
                if stop_candidates {
                    break;
                }
            }
        }
    }

    RUNTIME_STALKER_LINKS.lock().pop(&link_key);
    Err(StalkerLinkFailure::Commands(
        last_error.unwrap_or_else(|| StalkerError::NoEndpoint { portal: safe_stalker_url(api_client.portal_url()) }),
    ))
}

/// Resolves one item's link for the container extension sampler.
///
/// Reuses the playback resolution path, account selection, the per-account client and the runtime
/// link cache, so sampling and playback share one `create_link` implementation and one cached answer,
/// without retrying sessions or remaining candidates on auth/rate refusals.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_stalker_link_for_sampling(
    app_config: &Arc<AppConfig>,
    http_client: &reqwest::Client,
    proxies: Option<&ProxyManager>,
    input: &ConfigInput,
    account_name: &str,
    provider_id: u32,
) -> Result<Option<Arc<str>>, StalkerLinkFailure> {
    resolve_stalker_link_inner(
        app_config,
        http_client,
        proxies,
        input,
        account_name,
        provider_id,
        StalkerStreamKind::Movie,
        StalkerLinkOptions { force_refresh: false, allow_retries: false },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn runtime_cfg() -> StalkerInputConfig { StalkerInputConfig::default() }

    fn stalker_item(cmd: &str, descriptor: Option<StalkerPlaybackMode>) -> StalkerPlaylistItem {
        let mut item = StalkerPlaylistItem { stream_id: 1063, cmd: cmd.into(), ..StalkerPlaylistItem::default() };
        if let Some(mode) = descriptor {
            item.playback_descriptor = Some(shared::model::stalker::StalkerPlaybackDescriptorDto {
                primary_mode: mode,
                candidates: vec![shared::model::stalker::StalkerCommandVariantDto {
                    cmd: cmd.to_string(),
                    playback_mode: mode,
                    ..Default::default()
                }],
                capabilities: None,
            });
        }
        item
    }

    /// Stalker config whose device profile carries `mac`.
    fn stalker_cfg_with_mac(mac: &str) -> StalkerInputConfig {
        StalkerInputConfig {
            device: Some(tuliprox_core::model::StalkerDeviceProfile {
                mac_address: Some(mac.to_string()),
                ..Default::default()
            }),
            ..StalkerInputConfig::default()
        }
    }

    /// Stalker input `main` with one enabled alias `saray8`; each account has its own MAC.
    fn input_with_alias() -> ConfigInput {
        ConfigInput {
            id: 1,
            name: "main".into(),
            url: "http://portal.example".to_string(),
            stalker: Some(stalker_cfg_with_mac("00:1A:79:00:00:0A")),
            aliases: Some(vec![tuliprox_core::model::ConfigInputAlias {
                id: 2,
                name: "saray8".into(),
                url: "http://portal.example".to_string(),
                username: None,
                password: None,
                priority: 0,
                max_connections: 1,
                exp_date: None,
                stalker: Some(stalker_cfg_with_mac("00:1A:79:00:00:0B")),
                enabled: true,
            }]),
            ..ConfigInput::default()
        }
    }

    /// Portal identity fingerprint of an account, which keys its client and link cache.
    fn account_fingerprint(account: &ConfigInput) -> u64 {
        let url = resolve_stalker_portal_url(account).expect("portal url");
        account.stalker.as_ref().expect("stalker cfg").identity_fingerprint(&url)
    }

    /// An alias resolves to its own MAC, id and portal identity.
    #[test]
    fn stalker_account_resolves_alias_with_its_own_mac() {
        let input = input_with_alias();

        let main = stalker_account(&input, "main").expect("main account");
        let alias = stalker_account(&input, "saray8").expect("alias account");

        let mac = |account: &ConfigInput| {
            account.stalker.as_ref().and_then(|cfg| cfg.device.as_ref()).and_then(|d| d.mac_address.clone())
        };
        assert_eq!(mac(&main).as_deref(), Some("00:1A:79:00:00:0A"));
        assert_eq!(mac(&alias).as_deref(), Some("00:1A:79:00:00:0B"));
        assert_eq!(alias.id, 2);
        assert_ne!(account_fingerprint(&main), account_fingerprint(&alias));
    }

    /// The input's own name borrows the input instead of building an alias view.
    #[test]
    fn stalker_account_returns_the_input_for_its_own_name() {
        let input = input_with_alias();

        let main = stalker_account(&input, "main").expect("main account");

        assert!(matches!(main, Cow::Borrowed(_)));
        assert_eq!(main.id, input.id);
    }

    /// An unknown account name yields no account.
    #[test]
    fn stalker_account_is_none_for_unknown_name() {
        let input = input_with_alias();

        assert!(stalker_account(&input, "missing").is_none());
    }

    #[test]
    fn playback_candidates_prefers_the_persisted_descriptor() {
        let item = stalker_item("ffrt http://portal.example/ch/1063", Some(StalkerPlaybackMode::TempLinkFlussonic));

        let candidates = playback_candidates(&item);

        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].0, "ffrt http://portal.example/ch/1063");
        assert_eq!(candidates[0].1, StalkerPlaybackMode::TempLinkFlussonic);
    }

    #[test]
    fn playback_candidates_falls_back_to_the_stored_cmd() {
        let item = stalker_item("ffrt http://portal.example/ch/1063", None);

        let candidates = playback_candidates(&item);

        assert_eq!(candidates.len(), 1, "an item without a descriptor is still resolvable from its stored cmd");
        assert_eq!(candidates[0].0, "ffrt http://portal.example/ch/1063");
        assert_eq!(candidates[0].1, StalkerPlaybackMode::DirectUrl);
    }

    #[test]
    fn playback_candidates_skips_blank_candidates() {
        let mut item = stalker_item("ffrt http://portal.example/ch/1063", None);
        item.playback_descriptor = Some(shared::model::stalker::StalkerPlaybackDescriptorDto {
            primary_mode: StalkerPlaybackMode::TempLinkNginx,
            candidates: vec![shared::model::stalker::StalkerCommandVariantDto {
                cmd: "   ".to_string(),
                playback_mode: StalkerPlaybackMode::TempLinkNginx,
                ..Default::default()
            }],
            capabilities: None,
        });

        let candidates = playback_candidates(&item);

        assert_eq!(candidates.len(), 1);
        assert_eq!(
            candidates[0].1,
            StalkerPlaybackMode::TempLinkNginx,
            "the descriptor still names the mode the portal expects"
        );
        assert_eq!(candidates[0].0, "ffrt http://portal.example/ch/1063");
    }

    #[test]
    fn playback_candidates_are_empty_without_any_command() {
        let item = stalker_item("", None);

        assert_eq!(playback_candidates(&item).len(), 0);
    }

    #[test]
    fn raw_group_catalog_is_published_at_the_input_storage_root() {
        let stalker_path = std::path::Path::new("/storage/input_portal/stalker");
        assert_eq!(raw_group_catalog_storage_path(stalker_path), std::path::Path::new("/storage/input_portal"));
    }

    #[test]
    fn runtime_client_cache_key_changes_with_endpoint_preference() {
        let mut cfg = runtime_cfg();
        let key_a = runtime_client_cache_key("http://portal.example", &cfg, "direct");
        cfg.endpoint_preference = shared::model::stalker::StalkerEndpointPreference::Portal;
        let key_b = runtime_client_cache_key("http://portal.example", &cfg, "direct");
        assert_ne!(key_a, key_b);
    }

    #[test]
    fn runtime_client_cache_key_changes_with_size_caps() {
        let mut cfg = runtime_cfg();
        let key_a = runtime_client_cache_key("http://portal.example", &cfg, "direct");
        cfg.size_caps =
            Some(tuliprox_core::model::StalkerSizeCaps { create_link_kb: 128, ordered_list_mb: 8, get_epg_mb: 64 });
        let key_b = runtime_client_cache_key("http://portal.example", &cfg, "direct");
        assert_ne!(key_a, key_b);
    }

    #[test]
    fn runtime_client_cache_key_does_not_leak_credentials() {
        let mut cfg = runtime_cfg();
        cfg.username = Some("secret_user".to_string());
        cfg.password = Some("secret_pass".to_string());
        let key = runtime_client_cache_key("http://portal.example", &cfg, "direct");
        assert!(!key.contains("secret_user"));
        assert!(!key.contains("secret_pass"));
        // Different credentials must still produce a different cache key so two
        // inputs against the same portal never share a client.
        let mut other = cfg.clone();
        other.password = Some("other_pass".to_string());
        let other_key = runtime_client_cache_key("http://portal.example", &other, "direct");
        assert_ne!(key, other_key);
        let proxy_key = runtime_client_cache_key("http://portal.example", &cfg, "proxyhash");
        assert_ne!(key, proxy_key);
    }

    #[test]
    fn runtime_client_cache_keeps_session_client_alive() -> Result<(), TuliproxError> {
        let http = reqwest::Client::new();
        let cfg = runtime_cfg();
        let first = cached_runtime_stalker_client(&http, "http://portal.example".to_string(), &cfg, "direct")?;
        let weak = Arc::downgrade(&first);
        drop(first);

        let second = cached_runtime_stalker_client(&http, "http://portal.example".to_string(), &cfg, "direct")?;

        assert!(weak.upgrade().is_some());
        let upgraded = weak.upgrade().ok_or_else(|| TuliproxError::ProviderConnection("client dropped".to_string()))?;
        assert!(Arc::ptr_eq(&upgraded, &second));
        Ok(())
    }

    #[test]
    fn resolved_link_cache_can_be_forced_stale() {
        let key = RuntimeLinkKey { fingerprint: 8, generation: 1, provider_id: 43, kind: StalkerStreamKind::Live };
        cache_resolved_link(key, "http://stream.example/live".into());
        assert_eq!(cached_resolved_link(key, false).as_deref(), Some("http://stream.example/live"));
        assert!(cached_resolved_link(key, true).is_none());
    }

    #[test]
    fn resolved_link_cache_is_scoped_to_the_published_generation() {
        let old = RuntimeLinkKey { fingerprint: 7, generation: 1, provider_id: 42, kind: StalkerStreamKind::Live };
        let current = RuntimeLinkKey { generation: 2, ..old };
        cache_resolved_link(old, "http://stream.example/old".into());
        assert!(cached_resolved_link(current, false).is_none());
    }

    #[tokio::test]
    async fn refresh_ownership_is_non_blocking_across_invocations() {
        let name: Arc<str> = "portal-a".into();
        let first = try_acquire_stalker_refresh(&name).await;
        assert!(first.is_some());
        assert!(try_acquire_stalker_refresh(&name).await.is_none());
        drop(first);
        assert!(try_acquire_stalker_refresh(&name).await.is_some());
    }

    #[tokio::test]
    async fn force_stalker_refresh_busy_is_visible_and_does_not_mutate_checkpoint() {
        use tuliprox_repository::stalker_generation_repository::{save_checkpoint, StalkerCheckpoint};

        let temp = tempfile::tempdir().expect("temporary Stalker storage");
        let input_name: Arc<str> = "force-busy-portal".into();
        let identity = 17;
        save_checkpoint(temp.path(), &StalkerCheckpoint::new(identity, 23, 0b1111, 123))
            .await
            .expect("checkpoint should persist");

        let refresh_permit = try_acquire_stalker_refresh(&input_name).await.expect("first refresh owns permit");
        let fetch = stalker_refresh_busy_fetch(&input_name, true, UpdateQualityPolicy::Bypass);

        assert_eq!(fetch.errors.len(), 1);
        assert!(!fetch.partial);
        assert!(fetch.persisted);
        let checkpoint = load_checkpoint(temp.path(), identity)
            .await
            .expect("checkpoint should load")
            .expect("checkpoint should remain present");
        assert_eq!(checkpoint.quality_bypass_mask, 0);

        drop(refresh_permit);
        assert!(try_acquire_stalker_refresh(&input_name).await.is_some());
    }

    #[tokio::test]
    async fn resolve_stalker_link_for_sampling_stops_on_auth_or_rate_refusal_without_retrying_candidates_or_session() {
        use arc_swap::{ArcSwap, ArcSwapOption};
        use shared::model::{
            ConfigInputOptionsDto, ConfigPaths, InputType, StalkerCommandVariantDto, StalkerPlaybackDescriptorDto,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tuliprox_core::{
            model::{Config, ConfigInputOptions, MediaToolCapabilities, SourcesConfig},
            utils::FileLockManager,
        };
        use tuliprox_repository::{
            stalker_generation_repository::{save_active_manifest, ClusterFiles, StalkerActiveManifest},
            stalker_repository::get_stalker_file_path,
        };

        for (status_line, label) in [("429 Too Many Requests", "429"), ("403 Forbidden", "403")] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.expect("bind");
            let addr = listener.local_addr().expect("addr");
            let handshake_calls = Arc::new(AtomicUsize::new(0));
            let create_link_calls = Arc::new(AtomicUsize::new(0));
            let h_calls = Arc::clone(&handshake_calls);
            let c_calls = Arc::clone(&create_link_calls);
            let status_owned = status_line.to_string();
            let server = tokio::spawn(async move {
                loop {
                    let Ok((mut socket, _)) = listener.accept().await else { break };
                    let h_calls = Arc::clone(&h_calls);
                    let c_calls = Arc::clone(&c_calls);
                    let status = status_owned.clone();
                    tokio::spawn(async move {
                        let mut buf = [0u8; 4096];
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        let req = String::from_utf8_lossy(&buf[..n]);
                        let (resp_status, body) = if req.contains("action=handshake") {
                            h_calls.fetch_add(1, Ordering::AcqRel);
                            ("200 OK".to_string(), r#"{"js":{"token":"tok"}}"#.to_string())
                        } else if req.contains("action=create_link") {
                            c_calls.fetch_add(1, Ordering::AcqRel);
                            (status, r#"{"error":"refused"}"#.to_string())
                        } else {
                            ("200 OK".to_string(), r#"{"js":[]}"#.to_string())
                        };
                        let resp = format!(
                            "HTTP/1.1 {resp_status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        );
                        let _ = socket.write_all(resp.as_bytes()).await;
                    });
                }
            });

            let dir = tempfile::tempdir().expect("tempdir");
            let stalker_cfg = stalker_cfg_with_mac("00:1A:79:00:00:99");
            let portal_url = format!("http://{addr}/stalker_portal/c/");
            let input = ConfigInput {
                id: 1,
                name: format!("sampling-refusal-{label}").into(),
                input_type: InputType::Stalker,
                url: portal_url.clone(),
                enabled: true,
                options: Some(ConfigInputOptions::from(&ConfigInputOptionsDto::default())),
                stalker: Some(stalker_cfg.clone()),
                ..ConfigInput::default()
            };
            let app_config = Arc::new(AppConfig {
                config: Arc::new(ArcSwap::from_pointee(Config {
                    storage_dir: dir.path().display().to_string(),
                    ..Config::default()
                })),
                sources: Arc::new(ArcSwap::from_pointee(SourcesConfig::default())),
                hdhomerun: Arc::new(ArcSwapOption::default()),
                plugins: Arc::default(),
                api_proxy: Arc::new(ArcSwapOption::default()),
                file_locks: Arc::new(FileLockManager::default()),
                paths: Arc::new(ArcSwap::from_pointee(ConfigPaths {
                    home_path: dir.path().display().to_string(),
                    config_path: dir.path().display().to_string(),
                    storage_path: dir.path().display().to_string(),
                    config_file_path: String::new(),
                    sources_file_path: String::new(),
                    mapping_file_path: None,
                    mapping_files_used: None,
                    template_file_path: None,
                    template_files_used: None,
                    failover_file_path: None,
                    api_proxy_file_path: String::new(),
                    custom_stream_response_path: None,
                })),
                custom_stream_response: Arc::new(ArcSwapOption::default()),
                access_token_secret: [0; 32],
                encrypt_secret: [0; 16],
                media_tools: Arc::new(MediaToolCapabilities::new()),
                failover: Arc::default(),
            });

            let storage = ensure_stalker_storage_path(&app_config, &input.name).await.expect("storage");
            let item = StalkerPlaylistItem {
                stream_id: 500,
                name: "Refused Movie".intern(),
                stream_kind: StalkerStreamKind::Movie,
                cmd: "ffmpeg http://portal/vod/500".intern(),
                playback_descriptor: Some(StalkerPlaybackDescriptorDto {
                    primary_mode: StalkerPlaybackMode::TempLinkNginx,
                    candidates: vec![
                        StalkerCommandVariantDto {
                            cmd: "ffmpeg http://portal/vod/500/a".to_string(),
                            playback_mode: StalkerPlaybackMode::TempLinkNginx,
                            ..Default::default()
                        },
                        StalkerCommandVariantDto {
                            cmd: "ffmpeg http://portal/vod/500/b".to_string(),
                            playback_mode: StalkerPlaybackMode::DirectUrl,
                            ..Default::default()
                        },
                    ],
                    capabilities: None,
                }),
                ..StalkerPlaylistItem::default()
            };
            tuliprox_repository::stalker_repository::persist_stalker_items(
                &app_config,
                &storage,
                StalkerStreamKind::Movie,
                &[item],
            )
            .await
            .expect("persist vod");
            let mut manifest = StalkerActiveManifest::empty(stalker_cfg.identity_fingerprint(&portal_url));
            manifest.vod =
                Some(ClusterFiles { generation: 1, data: get_stalker_file_path(&storage, StalkerStreamKind::Movie) });
            save_active_manifest(&storage, &manifest).await.expect("manifest");

            let http = reqwest::Client::new();
            let err = resolve_stalker_link_for_sampling(&app_config, &http, None, &input, &input.name, 500)
                .await
                .expect_err("refusal should return error");
            server.abort();

            assert!(
                matches!(err, StalkerLinkFailure::Commands(ref stalker_err) if stalker_err.is_rate_or_auth_refusal()),
                "{label}: expected refusal error, got {err:?}"
            );
            assert_eq!(
                create_link_calls.load(Ordering::Acquire),
                1,
                "{label}: sampling must stop after the first refusal without trying other candidates or load urls"
            );
            assert_eq!(
                handshake_calls.load(Ordering::Acquire),
                1,
                "{label}: sampling must not re-handshake on refusal"
            );
        }
    }
}
