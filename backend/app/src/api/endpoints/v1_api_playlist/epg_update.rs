//! Standalone EPG endpoints: trigger a refresh, test a candidate source, and report source health.

use crate::{
    api::{
        model::{create_resource_http_client_no_redirect, AppState},
        tasks::{run_epg_update, unknown_epg_update_names, EpgUpdateScope},
    },
    model::{EpgSourceOrigin, IcsEpgSourceConfig},
    processing::{
        input_cache::{load_input_status_async, resolve_input_storage_path, ClusterState},
        parser::xmltv::{build_epg_store_candidate, EpgIngestDocument, EpgIngestWindow},
    },
    utils::request::{classify_resource_destination, ResourceDestination},
};
use axum::{http::StatusCode, response::IntoResponse};
use futures::StreamExt;
use serde_json::json;
use shared::{
    model::{
        BlockHealthInfo, BlockHealthState, EpgSourceTestRequestDto, EpgSourceTestResultDto, EpgSourceTypeDto,
        EpgStoreStatus, EpgUpdateRequestDto, PlaylistUpdateState, SourceEditorHealthMapDto,
    },
    utils::{current_time_secs, sanitize_sensitive_info, Internable},
};
use std::{path::Path, sync::Arc, time::Duration};
use tokio::io::AsyncWriteExt;
use tuliprox_repository::epg_store::{read_epg_store_meta, EpgStorePaths, PersistedEpgStoreMeta};

/// How long `wait: true` holds the request before answering `202 Accepted` anyway.
const EPG_UPDATE_WAIT_LIMIT: Duration = Duration::from_secs(120);
/// Download cap and timeout of `POST /epg/source/test`.
const EPG_TEST_MAX_BYTES: u64 = 256 * 1024 * 1024;
const EPG_TEST_TIMEOUT: Duration = Duration::from_secs(60);

/// `POST /api/v1/epg/update`: starts a standalone EPG refresh.
///
/// Answers `202 Accepted` right away (the refresh queues behind a running one), or with the summary when the
/// request sets `wait` and the refresh finishes within the wait limit.
pub(in crate::api::endpoints) async fn epg_update(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Json(request): axum::extract::Json<EpgUpdateRequestDto>,
) -> impl IntoResponse + Send {
    let scope = EpgUpdateScope { targets: request.targets, epg_sources: request.epg_sources, policy: request.policy };
    let unknown = unknown_epg_update_names(&app_state, &scope);
    if !unknown.is_empty() {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": format!("Unknown {}", unknown.join(", "))})))
            .into_response();
    }
    let client = app_state.http_clients.default.load().as_ref().clone();
    let state = Arc::clone(&app_state);
    let task = tokio::spawn(async move { run_epg_update(&client, &state, scope).await });
    if !request.wait {
        return (StatusCode::ACCEPTED, axum::Json(json!({"status": "accepted"}))).into_response();
    }
    match tokio::time::timeout(EPG_UPDATE_WAIT_LIMIT, task).await {
        Ok(Ok(summary)) => (StatusCode::OK, axum::Json(summary)).into_response(),
        Ok(Err(err)) => {
            (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()}))).into_response()
        }
        // The refresh keeps running; its outcome arrives as an `EpgUpdate` event.
        Err(_) => (StatusCode::ACCEPTED, axum::Json(json!({"status": "running"}))).into_response(),
    }
}

/// `POST /api/v1/epg/source/test`: fetches a candidate source into a throwaway store and reports what it holds.
///
/// Only `http(s)` URLs are accepted, destinations local to this host (loopback, link-local and cloud metadata
/// addresses) are refused before and during the connection, and the download is bounded in size and time. The
/// live stores are never touched.
pub(in crate::api::endpoints) async fn epg_source_test(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Json(request): axum::extract::Json<EpgSourceTestRequestDto>,
) -> impl IntoResponse + Send {
    let result = match test_epg_source(&app_state, &request).await {
        Ok(result) => result,
        Err(error) => EpgSourceTestResultDto {
            ok: false,
            error: Some(sanitize_sensitive_info(&error).into_owned()),
            ..EpgSourceTestResultDto::default()
        },
    };
    axum::Json(result).into_response()
}

async fn test_epg_source(
    app_state: &AppState,
    request: &EpgSourceTestRequestDto,
) -> Result<EpgSourceTestResultDto, String> {
    let url = url::Url::parse(request.url.trim()).map_err(|err| format!("invalid url: {err}"))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err("only http and https sources can be tested".to_string());
    }
    let host = url.host_str().ok_or_else(|| "url has no host".to_string())?;
    if classify_resource_destination(host).await == ResourceDestination::Blocked {
        return Err("destination is not allowed".to_string());
    }
    let ics = match request.source_type {
        EpgSourceTypeDto::Xmltv => None,
        EpgSourceTypeDto::Ics => {
            let channel_id = request
                .channel_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .ok_or_else(|| "channel_id is required for ICS sources".to_string())?;
            Some((channel_id.intern(), IcsEpgSourceConfig::default()))
        }
    };

    let temp = tempfile::tempdir().map_err(|err| format!("temp dir: {err}"))?;
    let raw_file = temp.path().join("candidate");
    let downloaded = download_limited(app_state, &url, request, &raw_file).await?;

    let document = match ics.as_ref() {
        None => EpgIngestDocument::Xmltv,
        Some((channel_id, config)) => {
            EpgIngestDocument::Ics { channel_id: Arc::clone(channel_id), channel_title: None, config }
        }
    };
    let now = i64::try_from(current_time_secs()).unwrap_or(i64::MAX);
    let window = EpgIngestWindow {
        now,
        past_secs: shared::model::DEFAULT_EPG_PAST_RETENTION_SECS,
        future_secs: shared::model::DEFAULT_EPG_FUTURE_RETENTION_SECS,
    };
    let candidate =
        build_epg_store_candidate(&raw_file, document, EpgStorePaths::new(temp.path().join("store")), window)
            .await
            .map_err(|err| format!("could not parse source: {err}"))?;
    let stats = candidate.stats;
    candidate.discard();
    Ok(EpgSourceTestResultDto {
        ok: stats.channel_count > 0,
        error: (stats.channel_count == 0).then(|| "the source contains no channels".to_string()),
        channel_count: stats.channel_count,
        active_channel_count: stats.active_channel_count,
        programme_count: stats.programme_count,
        min_start: stats.min_start,
        max_stop: stats.max_stop,
        downloaded_bytes: downloaded,
    })
}

async fn download_limited(
    app_state: &AppState,
    url: &url::Url,
    request: &EpgSourceTestRequestDto,
    target: &Path,
) -> Result<u64, String> {
    // The resource client's DNS layer refuses addresses local to this host, so a public name cannot resolve
    // to a local address while the connection is built.
    let client = create_resource_http_client_no_redirect(&app_state.app_config).map_err(|err| err.to_string())?;
    let mut builder = client.get(url.clone()).timeout(EPG_TEST_TIMEOUT);
    for (name, value) in &request.headers {
        builder = builder.header(name.as_str(), value.as_str());
    }
    let response = builder.send().await.map_err(|err| format!("request failed: {err}"))?;
    if !response.status().is_success() {
        return Err(format!("source answered {}", response.status()));
    }
    let mut file = tokio::fs::File::create(target).await.map_err(|err| format!("temp file: {err}"))?;
    let mut written = 0u64;
    let mut body = response.bytes_stream();
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|err| format!("download failed: {err}"))?;
        written = written.saturating_add(u64::try_from(chunk.len()).unwrap_or(u64::MAX));
        if written > EPG_TEST_MAX_BYTES {
            return Err(format!("source is larger than {} MiB", EPG_TEST_MAX_BYTES / (1024 * 1024)));
        }
        file.write_all(&chunk).await.map_err(|err| format!("temp file: {err}"))?;
    }
    file.flush().await.map_err(|err| format!("temp file: {err}"))?;
    Ok(written)
}

fn timestamp(value: u64) -> Option<i64> { i64::try_from(value).ok() }

/// `GET /api/v1/playlist/source_status`: health of every input and shared EPG source, for the source editor.
pub(in crate::api::endpoints) async fn playlist_source_status(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let sources = app_state.app_config.sources.load_full();
    let storage_dir = app_state.app_config.config.load().storage_dir.clone();
    let epg_refreshing = app_state.playlist_updates.update_guard.is_epg_refresh_running();
    let mut health = SourceEditorHealthMapDto::default();

    for input in &sources.inputs {
        let path = resolve_input_storage_path(&storage_dir, &input.name).await;
        let status = load_input_status_async(&path).await;
        let failed_clusters: Vec<String> = status
            .clusters
            .iter()
            .filter(|(_, cluster)| cluster.status == ClusterState::Failed)
            .map(|(name, _)| name.clone())
            .collect();
        let failed_epg: Vec<String> = status
            .epg_sources
            .iter()
            .filter_map(|source| source.error.as_ref().map(|error| format!("EPG {}: {error}", source.label)))
            .collect();
        let state = match status.last_input_update.as_ref().map(|update| update.state) {
            None => BlockHealthState::Unknown,
            Some(PlaylistUpdateState::Failure) => BlockHealthState::Error,
            Some(PlaylistUpdateState::Success) if failed_clusters.is_empty() && failed_epg.is_empty() => {
                BlockHealthState::Ok
            }
            Some(PlaylistUpdateState::Partial | PlaylistUpdateState::Success) => BlockHealthState::Degraded,
        };
        let mut details: Vec<String> = failed_clusters.into_iter().map(|cluster| format!("{cluster} failed")).collect();
        details.extend(failed_epg);
        health.inputs.insert(
            input.name.to_string(),
            BlockHealthInfo {
                state,
                summary_label: input_summary_label(state).to_string(),
                details,
                last_success_at: status
                    .last_input_update
                    .as_ref()
                    .filter(|update| update.state != PlaylistUpdateState::Failure)
                    .and_then(|update| timestamp(update.timestamp)),
                last_attempt_at: status.last_input_update.as_ref().and_then(|update| timestamp(update.timestamp)),
            },
        );
    }

    for source in sources.shared_epg_sources() {
        let EpgSourceOrigin::Shared { store_dir_name, .. } = &source.source.origin else { continue };
        let paths = EpgStorePaths::shared(Path::new(&storage_dir), store_dir_name);
        let meta = tokio::task::spawn_blocking(move || read_epg_store_meta(&paths)).await.unwrap_or_default();
        health.epg_sources.insert(source.name.to_string(), epg_source_health(&meta, epg_refreshing));
    }

    axum::Json(health).into_response()
}

fn input_summary_label(state: BlockHealthState) -> &'static str {
    match state {
        BlockHealthState::Unknown => "Not updated yet",
        BlockHealthState::Ok => "Last update succeeded",
        BlockHealthState::Degraded => "Last update was partial",
        BlockHealthState::Error => "Last update failed",
        BlockHealthState::Updating => "Updating",
    }
}

fn epg_source_health(meta: &PersistedEpgStoreMeta, refreshing: bool) -> BlockHealthInfo {
    let (state, summary_label) = if refreshing {
        (BlockHealthState::Updating, "Updating".to_string())
    } else if meta.last_attempt_at.is_none() {
        (BlockHealthState::Unknown, "Not fetched yet".to_string())
    } else {
        match meta.status {
            EpgStoreStatus::Ok => {
                (BlockHealthState::Ok, format!("{} channels, {} programmes", meta.channel_count, meta.programme_count))
            }
            EpgStoreStatus::Degraded => (BlockHealthState::Degraded, "Serving last known good guide".to_string()),
            EpgStoreStatus::Error => (BlockHealthState::Error, "No usable guide".to_string()),
        }
    };
    let mut details = Vec::new();
    if let Some(error) = meta.last_error.as_ref() {
        details.push(error.clone());
    }
    if let Some(rejection) = meta.quality_rejection.as_ref() {
        details.push(format!("Quality gate: {}", rejection.reason));
    }
    BlockHealthInfo {
        state,
        summary_label,
        details,
        last_success_at: meta.last_successful_update_at,
        last_attempt_at: meta.last_attempt_at,
    }
}
