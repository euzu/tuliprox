use super::{
    persisted_validation::{
        confirmed_missing, sync_live_scan_directories_from_persisted, validate_sources_against_persisted_config,
    },
    revision::{read_file_revision, require_matching_revision, response_with_revision_header},
    secrets::{merge_sources_plugin_config, restore_signing_secrets},
};
use crate::{
    api::{
        api_utils::{internal_server_error, try_unwrap_body},
        config_file::{ConfigFile, CONFIG_SOURCES_SAVE_LOCK},
        model::AppState,
    },
    model::InputSource,
    utils::request::download_text_content,
};
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use log::{error, warn};
use serde_json::json;
use shared::{
    error::TuliproxError,
    model::{ConfigType, EventMessage, SourcesConfigDto},
    utils::HEADER_CONFIG_SOURCES_REVISION,
};
use std::{path::Path, sync::Arc};

/// Target-bouquet file updates derived from a sources configuration change.
struct BouquetMutationBatch {
    deletions: Vec<String>,
}

/// Collects bouquet deletions required by the new configuration.
/// Target IDs are runtime-local and therefore cannot establish persisted identity.
fn build_bouquet_mutation_batch(app_state: &Arc<AppState>, sources: &SourcesConfigDto) -> BouquetMutationBatch {
    let old_sources = app_state.app_config.sources.load();
    let mut old_target_names = std::collections::HashSet::new();
    for source in &old_sources.sources {
        for target in &source.targets {
            old_target_names.insert(target.name.clone());
        }
    }

    let mut new_target_names = std::collections::HashSet::new();
    for source_dto in &sources.sources {
        for target_dto in &source_dto.targets {
            new_target_names.insert(target_dto.name.trim().to_string());
        }
    }

    let deletions: Vec<String> = old_target_names.difference(&new_target_names).cloned().collect();

    BouquetMutationBatch { deletions }
}

/// Applies bouquet mutations under their shared lock.
async fn apply_bouquet_mutation_batch(
    app_state: &Arc<AppState>,
    batch: &BouquetMutationBatch,
) -> Result<(), TuliproxError> {
    tuliprox_repository::apply_target_bouquet_mutations_locked(&app_state.app_config, &[], &batch.deletions).await
}

/// Deletes the channel order files of targets the new configuration no longer has.
/// The configuration is live at this point, so a file that cannot be deleted is only logged.
async fn delete_channel_orders(app_state: &Arc<AppState>, targets: &[String]) {
    let repo = app_state.channel_order_repository();
    for target in targets {
        if let Err(err) = repo.delete_file(target).await {
            warn!("Failed to delete the channel order file of target '{target}': {err}");
        }
    }
}

async fn restore_sources_file(path: &Path, content: Option<&[u8]>) -> Result<(), std::io::Error> {
    if let Some(content) = content {
        return tuliprox_core::utils::write_file_atomic(path, content).await;
    }
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

async fn read_optional_file(path: &Path) -> Result<Option<Vec<u8>>, std::io::Error> {
    match tokio::fs::read(path).await {
        Ok(content) => Ok(Some(content)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

async fn snapshot_template_file(
    app_state: &Arc<AppState>,
    should_persist: bool,
) -> Result<Option<(String, Option<Vec<u8>>)>, std::io::Error> {
    if !should_persist {
        return Ok(None);
    }
    let path = {
        let config = app_state.app_config.config.load();
        let paths = app_state.app_config.paths.load();
        tuliprox_core::utils::resolve_template_persist_file_path(
            paths.template_file_path.as_deref().or(config.template_path.as_deref()),
            &paths.config_path,
        )
    };
    let content = read_optional_file(Path::new(&path)).await?;
    Ok(Some((path, content)))
}

/// The live scan directories before a sources save syncs them from
/// the persisted config. `None` means the live config had no library
/// block.
fn capture_live_scan_directories(app_state: &Arc<AppState>) -> Option<Vec<tuliprox_core::model::LibraryScanDirectory>> {
    app_state.app_config.config.load().library.as_ref().map(|library| library.scan_directories.clone())
}

/// Puts the captured live scan directories back, as part of the
/// sources rollback. The sources reload that follows validates
/// against the live snapshot, so the restored roots and the restored
/// sources file agree again.
fn restore_live_scan_directories(
    app_state: &Arc<AppState>,
    previous: Option<&[tuliprox_core::model::LibraryScanDirectory]>,
) {
    app_state.app_config.config.rcu(|current| {
        let mut next = (**current).clone();
        match previous {
            Some(directories) => {
                if let Some(library) = next.library.as_mut() {
                    library.scan_directories = directories.to_vec();
                } else {
                    let mut library =
                        tuliprox_core::model::LibraryConfig::from(&shared::model::LibraryConfigDto::default());
                    library.scan_directories = directories.to_vec();
                    next.library = Some(library);
                }
            }
            None => next.library = None,
        }
        Arc::new(next)
    });
}

pub(super) async fn roll_back_sources_after_update_failure(
    app_state: &Arc<AppState>,
    sources_file_path: &Path,
    original_sources_file: Option<&[u8]>,
    template_snapshot: Option<(&Path, Option<&[u8]>)>,
    previous_scan_directories: Option<Vec<tuliprox_core::model::LibraryScanDirectory>>,
    update_err: &TuliproxError,
) -> axum::response::Response {
    error!("Failed to complete sources configuration update: {update_err}");
    // The live roots go back first, before any fallible disk step: a
    // failed file restore must not leave the synced roots live, or a
    // retry would find them already equal to the persisted ones and
    // skip the rebuild. The rebuild runs over the restored roots, so
    // a build that captured the synced roots is followed by one that
    // publishes the restored state.
    restore_live_scan_directories(app_state, previous_scan_directories.as_deref());
    app_state.spawn_music_index_rebuild();
    if let Err(rollback_err) = restore_sources_file(sources_file_path, original_sources_file).await {
        error!("Failed to roll back source.yml after target bouquet mutation failure: {rollback_err}");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({
                "error": format!(
                    "Updating sources failed: {update_err}; rolling back source.yml also failed: {rollback_err}"
                )
            })),
        )
            .into_response();
    }
    if let Some((template_file_path, original_template_file)) = template_snapshot {
        if let Err(rollback_err) = restore_sources_file(template_file_path, original_template_file).await {
            error!("Failed to roll back template config after target bouquet mutation failure: {rollback_err}");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                axum::Json(json!({
                    "error": format!(
                        "Updating sources failed: {update_err}; rolling back the template config also failed: {rollback_err}"
                    )
                })),
            )
                .into_response();
        }
    }
    if let Err(reload_err) = ConfigFile::load_sources(app_state).await {
        error!("source.yml was rolled back, but reloading the previous runtime configuration failed: {reload_err}");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(json!({
                "error": format!(
                    "Updating sources failed: {update_err}; source.yml was restored but runtime reload failed: {reload_err}"
                )
            })),
        )
            .into_response();
    }
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        axum::Json(json!({
            "error": format!("Updating sources failed and persisted configuration was rolled back: {update_err}")
        })),
    )
        .into_response()
}

#[allow(clippy::too_many_lines)]
pub(super) async fn save_config_sources(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(mut sources): axum::extract::Json<SourcesConfigDto>,
) -> impl axum::response::IntoResponse + Send {
    let sources_file_path = app_state.app_config.paths.load().sources_file_path.clone();
    let _save_lock = app_state.app_config.file_locks.write_lock_str(CONFIG_SOURCES_SAVE_LOCK).await;
    let _source_lock = app_state.app_config.file_locks.write_lock(Path::new(&sources_file_path)).await;
    let _bouquet_mutation_lock =
        app_state.app_config.file_locks.write_lock_str(tuliprox_repository::TARGET_BOUQUET_MUTATION_LOCK).await;

    let current_revision = match read_file_revision(&sources_file_path).await {
        Ok(revision) => revision,
        Err(err) => {
            error!("Failed to read revision for source.yml '{sources_file_path}': {err}");
            return internal_server_error!();
        }
    };
    if let Some(response) =
        require_matching_revision(&headers, &current_revision, HEADER_CONFIG_SOURCES_REVISION, "source.yml")
    {
        return response;
    }
    let original_sources_file = match read_optional_file(Path::new(&sources_file_path)).await {
        Ok(content) => content,
        Err(err) => {
            error!("Failed to snapshot source.yml '{sources_file_path}' before save: {err}");
            return internal_server_error!();
        }
    };

    // The stored values behind the redacted secrets, with the signing
    // secrets and plugin configs as written. A missing file counts as no
    // stored values; a file that exists and cannot be read is an error.
    let stored_sources: shared::model::SourcesConfigDto = {
        let read_path = sources_file_path.clone();
        match tokio::task::spawn_blocking(move || {
            crate::config_loader::read_sources_file_with_written_sections(Path::new(&read_path))
        })
        .await
        {
            Ok(Ok(stored)) => stored,
            Ok(Err(err)) => {
                if confirmed_missing(Path::new(&sources_file_path)).await {
                    shared::model::SourcesConfigDto::default()
                } else {
                    error!("Failed to read source.yml '{sources_file_path}': {err}");
                    return internal_server_error!();
                }
            }
            Err(err) => {
                error!("Failed to read source.yml '{sources_file_path}': {err}");
                return internal_server_error!();
            }
        }
    };
    if let Err(err) = restore_signing_secrets(&mut sources, &stored_sources) {
        error!("Failed to merge sources secrets: {err}");
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err}))).into_response();
    }
    if let Err(err) = merge_sources_plugin_config(&mut sources, &stored_sources, |id| {
        #[cfg(feature = "plugins")]
        {
            app_state.plugins.as_ref().and_then(|p| p.input_form_secret_paths(id))
        }
        #[cfg(not(feature = "plugins"))]
        {
            let _ = id;
            None
        }
    }) {
        error!("Failed to merge sources secrets: {err}");
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err}))).into_response();
    }

    if let Err(err) = validate_sources_against_persisted_config(&app_state, &sources).await {
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
    }

    let (templates_to_persist, prepared_templates) =
        match crate::config_loader::validate_source_config_for_persist(&app_state.app_config, &sources).await {
            Ok(value) => value,
            Err(err) => {
                error!("Failed to validate source.yml {err}");
                return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()})))
                    .into_response();
            }
        };

    let template_snapshot = match snapshot_template_file(&app_state, templates_to_persist.is_some()).await {
        Ok(snapshot) => snapshot,
        Err(err) => {
            error!("Failed to snapshot template config before save: {err}");
            return internal_server_error!();
        }
    };

    if let Some(template_definition) = templates_to_persist.as_ref() {
        if let Err(err) =
            crate::config_loader::persist_templates_config(&app_state.app_config, template_definition).await
        {
            error!("Failed to save template config {err}");
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                .into_response();
        }
    }

    // Derive lifecycle changes from the currently loaded configuration before it is replaced.
    let bouquet_mutations = build_bouquet_mutation_batch(&app_state, &sources);

    match crate::config_loader::replace_source_config_from_user_edit_with_templates(
        &app_state.app_config,
        None,
        sources,
        prepared_templates.as_deref(),
    )
    .await
    {
        Ok(_) => {}
        Err(err) => {
            error!("Failed to persist source.yml {err}");
            if let Some((template_file_path, original_template_file)) = template_snapshot.as_ref() {
                if let Err(rollback_err) =
                    restore_sources_file(Path::new(template_file_path), original_template_file.as_deref()).await
                {
                    error!("Failed to roll back template config after source.yml save failure: {rollback_err}");
                }
            }
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                .into_response();
        }
    }

    // The reload validates against the live snapshot: bring its scan
    // directories to the persisted state first, or a directory the
    // persisted check just accepted would fail here and roll back.
    // The previous roots ride along into every rollback below, so a
    // failed save leaves the live roots as they were and a retry
    // syncs (and rebuilds the music index) again.
    let previous_scan_directories = capture_live_scan_directories(&app_state);
    let scan_directories_synced = match sync_live_scan_directories_from_persisted(&app_state).await {
        Ok(changed) => changed,
        Err(sync_err) => {
            return roll_back_sources_after_update_failure(
                &app_state,
                Path::new(&sources_file_path),
                original_sources_file.as_deref(),
                template_snapshot.as_ref().map(|(path, content)| (Path::new(path), content.as_deref())),
                previous_scan_directories.clone(),
                &sync_err,
            )
            .await;
        }
    };

    // Reload before deleting bouquets so a failed reload can restore the persisted
    // configuration without having touched target-local state.
    if let Err(reload_err) = ConfigFile::load_sources(&app_state).await {
        return roll_back_sources_after_update_failure(
            &app_state,
            Path::new(&sources_file_path),
            original_sources_file.as_deref(),
            template_snapshot.as_ref().map(|(path, content)| (Path::new(path), content.as_deref())),
            previous_scan_directories.clone(),
            &reload_err,
        )
        .await;
    }

    // The mutation lock prevents concurrent bouquet writes from observing a partial lifecycle update.
    if let Err(mutation_err) = apply_bouquet_mutation_batch(&app_state, &bouquet_mutations).await {
        return roll_back_sources_after_update_failure(
            &app_state,
            Path::new(&sources_file_path),
            original_sources_file.as_deref(),
            template_snapshot.as_ref().map(|(path, content)| (Path::new(path), content.as_deref())),
            previous_scan_directories.clone(),
            &mutation_err,
        )
        .await;
    }

    delete_channel_orders(&app_state, &bouquet_mutations.deletions).await;

    // A sync that changed the live scan roots only takes effect for
    // music once the index rebuilds over them; the source reload has
    // succeeded by now, so the rebuild can run.
    if scan_directories_synced {
        app_state.spawn_music_index_rebuild();
    }

    app_state.active_provider.update_config(&app_state.app_config);
    let updated_revision = match read_file_revision(&sources_file_path).await {
        Ok(revision) => revision,
        Err(err) => {
            error!("Failed to read updated revision for source.yml '{sources_file_path}': {err}");
            return internal_server_error!();
        }
    };
    app_state.event_manager.send_event(EventMessage::ConfigChange(ConfigType::Sources));
    response_with_revision_header(StatusCode::OK.into_response(), HEADER_CONFIG_SOURCES_REVISION, &updated_revision)
}

pub(super) async fn config_batch_content(
    axum::extract::Path(input_id): axum::extract::Path<u16>,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    if let Some(config_input) = app_state.app_config.get_input_by_id(input_id) {
        // The url is changed at this point, we need the raw url for the batch file
        if let Some(batch_url) = config_input.t_batch_url.as_ref() {
            let snapshot = app_state.http_clients.proxy_manager.snapshot();
            let Ok(input_source) =
                InputSource::for_request_url_in(&config_input, batch_url.to_owned(), Some(&snapshot))
            else {
                return internal_server_error!();
            };
            let Some(route) = input_source.proxy_route() else {
                return internal_server_error!();
            };
            return match download_text_content(
                &app_state.app_config,
                &route.clients.default,
                &input_source,
                None,
                None,
                false,
            )
            .await
            {
                Ok((content, _path)) => {
                    // Return CSV with explicit content-type
                    try_unwrap_body!(axum::response::Response::builder()
                        .status(axum::http::StatusCode::OK)
                        .header(axum::http::header::CONTENT_TYPE, "text/csv; charset=utf-8")
                        .body(content))
                }
                Err(err) => {
                    error!("Failed to read batch file: {err}");
                    internal_server_error!()
                }
            };
        }
    }
    (axum::http::StatusCode::NOT_FOUND, axum::Json(json!({"error": "Input not found or batch URL missing"})))
        .into_response()
}
