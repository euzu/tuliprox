use super::{
    permissions::{decode_permissions, filter_app_config_by_permissions, has_any_permission},
    persisted_validation::validate_library_input_directories,
    revision::{read_file_revision, require_matching_revision, response_with_revision_header},
    secrets::{
        masked_field_without_stored_value, prepare_error_answer, resolve_checked_field_refs,
        restore_checked_field_refs, restore_subsonic_secrets_from_written, restore_written_filters,
        restore_written_plugin_lists, restore_written_scrobbling, restore_written_sources_in_answer,
    },
};
use crate::{
    api::{
        api_utils::internal_server_error,
        config_file::{ConfigFile, CONFIG_SOURCES_SAVE_LOCK},
        model::AppState,
    },
    auth::AuthBearer,
    config_loader::{persist_messaging_templates, prepare_sources_batch, prepare_users},
    model::{recording_reload_outcome, validate_library_paths_from_dto, RecordingReloadOutcome, SourcesConfig},
};
use axum::{
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
};
use log::error;
use serde_json::json;
use shared::{
    error::TuliproxError,
    model::{
        permission::{Permission, PermissionSet},
        ConfigDto, PlaylistUpdateScopeDto, SourcesConfigDto,
    },
    utils::{
        HEADER_CONFIG_API_PROXY_REVISION, HEADER_CONFIG_MAIN_REVISION, HEADER_CONFIG_SOURCES_REVISION,
        HEADER_PLAYLIST_SCOPE_REVISION,
    },
};
use std::{path::Path, sync::Arc};

async fn intern_save_config_main(file_path: &str, backup_dir: &str, cfg: &ConfigDto) -> Option<TuliproxError> {
    match crate::config_loader::save_main_config(file_path, backup_dir, cfg).await {
        Ok(()) => {}
        Err(err) => {
            error!("Failed to save config.yml {err}");
            return Some(err);
        }
    }
    None
}

/// Decide what an incoming config does to the recording block.
///
/// Counting the queue is the root check: an entry only exists while a
/// recording it points at is expected to be found.
async fn recording_reload_for(app_state: &Arc<AppState>, incoming: &ConfigDto) -> RecordingReloadOutcome {
    let current = app_state.app_config.config.load();
    let Some(current_recording) = current.recording() else {
        return RecordingReloadOutcome::Unchanged;
    };
    let incoming_recording = incoming.video.as_ref().and_then(|video| video.recording.as_ref());
    let Some(incoming_recording) = incoming_recording else {
        return RecordingReloadOutcome::Unchanged;
    };
    let mut incoming_recording = tuliprox_core::model::RecordingConfig::from(incoming_recording);
    // The running config holds the prepared (home-resolved) directory, the
    // incoming DTO the raw configured one; compare like with like.
    incoming_recording.directory = tuliprox_core::model::resolve_recording_directory(
        &incoming_recording.directory,
        &app_state.app_config.paths.load().home_path,
    );
    let existing = app_state.recording.queue.committed_snapshot().await.1.len();
    recording_reload_outcome(current_recording, &incoming_recording, existing)
}

/// The filters of the main config use templates, so they are compiled here and not by `prepare`. `${env:VAR}`
/// is replaced like the file reader does it. The answer is the config with its filters.
pub(super) async fn compile_config_filters(
    app_state: &Arc<AppState>,
    cfg: &ConfigDto,
) -> Result<crate::model::Config, TuliproxError> {
    let mut config = crate::model::Config::from(cfg);
    let as_sent = config.clone();
    config.resolve_filter_texts();
    if !config.has_filters() {
        return Ok(config);
    }
    // The paths of the saved config count, they can change together with a filter.
    let mut paths = (*app_state.app_config.paths.load_full()).clone();
    paths.template_file_path = None;
    paths.mapping_file_path = None;
    let templates = ConfigFile::load_prepared_global_templates_with_config(&paths, &config).await?;
    // The message quotes the filter, so it is made from the text as it was sent, without the values of variables.
    let filters = config.compile_filters(templates.as_deref()).map_err(|_| {
        as_sent.compile_filters(templates.as_deref()).err().unwrap_or_else(|| {
            TuliproxError::ConfigBase("A filter is invalid after its `${env:VAR}` references are replaced".to_string())
        })
    })?;
    config.set_filters(filters);
    Ok(config)
}

pub(super) fn apply_config_filters(app_state: &Arc<AppState>, saved: &crate::model::Config) {
    let history = saved.reverse_proxy.as_ref().and_then(|proxy| proxy.stream_history.as_ref());
    app_state.connection_manager.set_history_filter(history.and_then(|history| history.filter.clone()));
    app_state.app_config.config.rcu(|current| {
        let mut next = current.as_ref().clone();
        next.copy_filters_from(saved);
        Arc::new(next)
    });
}

#[allow(clippy::too_many_lines)]
pub(super) async fn save_config_main(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(mut cfg): axum::extract::Json<ConfigDto>,
) -> impl axum::response::IntoResponse + Send {
    let (file_path, backup_dir) = {
        let paths = app_state.app_config.paths.load();
        let config = app_state.app_config.config.load();
        (paths.config_file_path.clone(), config.get_backup_dir().to_string())
    };

    let _save_lock = app_state.app_config.file_locks.write_lock_str(CONFIG_SOURCES_SAVE_LOCK).await;
    let _lock = app_state.app_config.file_locks.write_lock(Path::new(&file_path)).await;
    let current_revision = match read_file_revision(&file_path).await {
        Ok(revision) => revision,
        Err(err) => {
            error!("Failed to read revision for config.yml '{file_path}': {err}");
            return internal_server_error!();
        }
    };
    if let Some(response) =
        require_matching_revision(&headers, &current_revision, HEADER_CONFIG_MAIN_REVISION, "config.yml")
    {
        return response;
    }

    // The page was filled from the env-resolved config and edits neither list:
    // the marketplace sources and the plugin entries keep their written form.
    // A redacted messaging secret is restored from the messaging part of
    // this same read, which is resolved everywhere except the written
    // sections; the runtime config rewrites the headers and the token would
    // land in the file as text. Without the restore the round-trip would
    // write the mask over the real token and silently break the channel.
    // This read does not prepare the config, so a broken file can be
    // repaired by a valid save instead of being refused here.
    {
        let read_path = file_path.clone();
        let written = tokio::task::spawn_blocking(move || {
            crate::config_loader::read_config_file_with_written_sections(&read_path)
        })
        .await;
        match written {
            Ok(Ok(written)) => {
                if let (Some(incoming), Some(stored)) = (cfg.messaging.as_mut(), written.messaging.as_ref()) {
                    incoming.restore_redacted_secrets(stored);
                }
                restore_written_plugin_lists(&mut cfg, &written);
                restore_subsonic_secrets_from_written(&mut cfg, &written);
                restore_written_filters(&mut cfg, &written);
                if let (Some(incoming), Some(stored)) = (
                    cfg.web_ui.as_mut().and_then(|web_ui| web_ui.auth.as_mut()),
                    written.web_ui.as_ref().and_then(|web_ui| web_ui.auth.as_ref()),
                ) {
                    incoming.restore_redacted_secrets(stored);
                }
                if let (Some(incoming), Some(stored)) = (cfg.reverse_proxy.as_mut(), written.reverse_proxy.as_ref()) {
                    incoming.restore_redacted_secrets(stored);
                }
            }
            Ok(Err(err)) => {
                error!("Failed to read config.yml '{file_path}': {err}");
                return internal_server_error!();
            }
            Err(err) => {
                error!("Failed to read config.yml '{file_path}': {err}");
                return internal_server_error!();
            }
        }
    }

    // A mask with no stored value to restore from must not be
    // written over the file as if it were the credential.
    if let Some(field) = masked_field_without_stored_value(&cfg) {
        let error = format!("{field} was sent redacted without a stored value; please re-enter the secret");
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": error}))).into_response();
    }

    // Fields that are checked strictly on save are checked on a copy with
    // the references resolved, so a reference can be typed into them. The
    // saved copy keeps the references.
    let mut validation_cfg = cfg.clone();
    resolve_checked_field_refs(&mut validation_cfg);
    if validation_cfg.prepare(false).is_err() {
        let answer = prepare_error_answer(&cfg);
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": answer}))).into_response();
    }
    restore_checked_field_refs(&mut validation_cfg, &cfg);
    cfg = validation_cfg;
    let config_with_filters = match compile_config_filters(&app_state, &cfg).await {
        Ok(config) => config,
        Err(err) => {
            return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()})))
                .into_response();
        }
    };
    if !cfg.is_valid() {
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Invalid content"}))).into_response();
    }
    {
        // Validate a copy with `${env:VAR}` references resolved, the
        // same way the file reader resolves them. The saved copy
        // keeps the references as written.
        let mut validation_cfg = cfg.clone();
        if let Some(subsonic) = validation_cfg.subsonic.as_mut() {
            let api_url = tuliprox_core::utils::resolve_env_var(&subsonic.scrobbling.listenbrainz.api_url);
            subsonic.scrobbling.listenbrainz.api_url = api_url;
            for secret in [
                &mut subsonic.scrobbling.lastfm.api_key,
                &mut subsonic.scrobbling.lastfm.api_secret,
                &mut subsonic.artist_images.theaudiodb_api_key,
                &mut subsonic.artist_images.fanart_api_key,
            ] {
                if let Some(value) = secret.as_mut() {
                    *value = tuliprox_core::utils::resolve_env_var(value);
                }
            }
        }
        let next_config = crate::model::Config::from(&validation_cfg);
        if let Some(subsonic) = next_config.subsonic.as_ref() {
            if let Err(err) = subsonic.prepare() {
                return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()})))
                    .into_response();
            }
        }
        if let Some(web_player) = next_config.web_player.as_ref() {
            if let Err(err) = web_player.prepare() {
                return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()})))
                    .into_response();
            }
        }
        let sources = app_state.app_config.sources.load();
        if let Err(err) = crate::model::ProxyAssignments::from_config(&next_config, &sources, true) {
            return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()})))
                .into_response();
        }
    }
    let reload = recording_reload_for(&app_state, &cfg).await;
    if let RecordingReloadOutcome::Refused(refusal) = &reload {
        return (axum::http::StatusCode::CONFLICT, axum::Json(json!({"error": refusal.to_string()}))).into_response();
    }
    if let Err(err) = validate_library_paths_from_dto(&cfg) {
        (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response()
    } else if let Err(err) = validate_library_input_directories(&app_state, &cfg).await {
        // Renaming or removing a directory an input selects must not
        // persist: the next config load would reject the sources.
        (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response()
    } else {
        if let Err(err) = persist_messaging_templates(&app_state.app_config, &mut cfg).await {
            error!("Failed to persist messaging templates: {err}");
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                .into_response();
        }

        if let Some(err) = intern_save_config_main(&file_path, &backup_dir, &cfg).await {
            return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
                .into_response();
        }
        // Checked above, so they count at once, also when general hot reload is disabled.
        apply_config_filters(&app_state, &config_with_filters);
        if let Some(hls) = cfg.reverse_proxy.as_ref().and_then(|proxy| proxy.hls_cache.as_ref()) {
            let minimum = hls.min_origin_target_duration_secs;
            // Apply these validated preferences even when general hot reload is disabled.
            let segment_timeout = hls.origin_segment_timeout_ms;
            let manifest_timeout = hls.origin_manifest_timeout_ms;
            app_state.app_config.config.rcu(|current| {
                let mut next = current.as_ref().clone();
                if let Some(hls) = next.reverse_proxy.as_mut().and_then(|proxy| proxy.hls_cache.as_mut()) {
                    hls.min_origin_target_duration_secs = minimum;
                    hls.origin_segment_timeout_ms = segment_timeout;
                    hls.origin_manifest_timeout_ms = manifest_timeout;
                }
                Arc::new(next)
            });
            app_state.hls.proxy.update_origin_preferences(minimum, segment_timeout, manifest_timeout.get());
        }
        let updated_revision = match read_file_revision(&file_path).await {
            Ok(revision) => revision,
            Err(err) => {
                error!("Failed to read updated revision for config.yml '{file_path}': {err}");
                return internal_server_error!();
            }
        };
        // A setting that will not take effect until a restart has to say so,
        // or the operator reads the 200 as "applied" and waits forever.
        let pending: Vec<String> = match &reload {
            RecordingReloadOutcome::Applied { restart_required, .. } => {
                restart_required.iter().map(|field| format!("{field:?}")).collect()
            }
            _ => Vec::new(),
        };
        let body = if pending.is_empty() {
            StatusCode::OK.into_response()
        } else {
            (StatusCode::OK, axum::Json(json!({"restart_required": pending}))).into_response()
        };
        response_with_revision_header(body, HEADER_CONFIG_MAIN_REVISION, &updated_revision)
    }
}

/// Compare before permission filtering, using the same batch promotion as the runtime.
fn matches_playlist_scope(displayed: &SourcesConfigDto, loaded: &PlaylistUpdateScopeDto) -> bool {
    let Ok(sources) = SourcesConfig::try_from(displayed) else { return false };
    let displayed_scope = sources.playlist_update_scope();
    if displayed_scope == *loaded {
        return true;
    }
    if displayed_scope.sources != loaded.sources || !displayed.inputs.iter().any(|input| input.input_type.is_batch()) {
        return false;
    }

    // Startup assigns sequential IDs after expanding batches. Reloads and the editor
    // expand batches after assigning IDs, so also compare the startup allocation.
    let mut displayed = displayed.clone();
    let ids = displayed.inputs.iter_mut().flat_map(|input| {
        std::iter::once(&mut input.id).chain(input.aliases.iter_mut().flatten().map(|alias| &mut alias.id))
    });
    for (index, id) in ids.enumerate() {
        let Ok(assigned) = u16::try_from(index + 1) else { return false };
        *id = assigned;
    }
    SourcesConfig::try_from(&displayed).is_ok_and(|sources| sources.playlist_update_scope() == *loaded)
}

/// The live music flags of the running config: the Subsonic REST
/// switch, and whether the published music index holds any track
/// (music usable through the Web UI).
fn live_music_flags(app_state: &AppState) -> (bool, bool) {
    let subsonic = app_state.app_config.config.load().subsonic.as_ref().is_some_and(|config| config.enabled);
    (subsonic, app_state.music_index.load().track_count() > 0)
}

/// Filters one prepared config for the caller and answers it
/// with the revision headers the response carries.
fn finish_config_response(
    app_state: &AppState,
    mut app_config: shared::model::AppConfigDto,
    permissions: Option<PermissionSet>,
    main_revision: &str,
    sources_revision: &str,
    api_proxy_revision: &str,
) -> axum::response::Response {
    let loaded_scope = app_state.app_config.sources.load().playlist_update_scope();
    let scope_matches = matches_playlist_scope(&app_config.sources, &loaded_scope);
    let (live_subsonic_enabled, live_music_enabled) = live_music_flags(app_state);
    filter_app_config_by_permissions(&mut app_config, permissions, live_subsonic_enabled, live_music_enabled);
    let has_visible_targets = app_config.sources.sources.iter().any(|source| !source.targets.is_empty());
    let mut response = axum::response::Json(app_config).into_response();
    if scope_matches && has_visible_targets {
        response = response_with_revision_header(response, HEADER_PLAYLIST_SCOPE_REVISION, &loaded_scope.revision());
    }
    let response = response_with_revision_header(response, HEADER_CONFIG_MAIN_REVISION, main_revision);
    let response = response_with_revision_header(response, HEADER_CONFIG_SOURCES_REVISION, sources_revision);
    response_with_revision_header(response, HEADER_CONFIG_API_PROXY_REVISION, api_proxy_revision)
}

pub(super) async fn get_config_common(
    app_state: &Arc<AppState>,
    permissions: Option<PermissionSet>,
) -> axum::response::Response {
    let (config_file_path, sources_file_path, api_proxy_file_path) = {
        let paths = app_state.app_config.paths.load();
        (paths.config_file_path.clone(), paths.sources_file_path.clone(), paths.api_proxy_file_path.clone())
    };

    let main_revision = match read_file_revision(&config_file_path).await {
        Ok(revision) => revision,
        Err(err) => {
            error!("Failed to read revision for config.yml '{config_file_path}': {err}");
            return internal_server_error!();
        }
    };
    let _sources_lock = app_state.app_config.file_locks.read_lock(Path::new(&sources_file_path)).await;
    let sources_revision = match read_file_revision(&sources_file_path).await {
        Ok(revision) => revision,
        Err(err) => {
            error!("Failed to read revision for source.yml '{sources_file_path}': {err}");
            return internal_server_error!();
        }
    };
    let api_proxy_revision = match read_file_revision(&api_proxy_file_path).await {
        Ok(revision) => revision,
        Err(err) => {
            error!("Failed to read revision for api-proxy.yml '{api_proxy_file_path}': {err}");
            return internal_server_error!();
        }
    };

    let read_result = {
        let paths = app_state.app_config.paths.load();
        crate::config_loader::read_app_config_dto_tolerant(&paths, true, false).await
    };
    // The plugin lists go out as written: the copy above is env-resolved, and a
    // `${env:VAR}` in a plugin setting or a marketplace source url must not
    // reach the page resolved. `save_config_main` restores both from the file.
    let written = {
        let read_path = config_file_path.clone();
        tokio::task::spawn_blocking(move || crate::config_loader::read_config_file_with_written_sections(&read_path))
            .await
    };
    let written = match written {
        Ok(Ok(written)) => written,
        Ok(Err(err)) => {
            error!("Failed to read config.yml '{config_file_path}': {err}");
            return internal_server_error!();
        }
        Err(err) => {
            error!("Failed to read config.yml '{config_file_path}': {err}");
            return internal_server_error!();
        }
    };
    match read_result {
        Ok(mut app_config) => {
            restore_written_plugin_lists(&mut app_config.config, &written);
            restore_written_scrobbling(&mut app_config.config, &written);
            restore_written_filters(&mut app_config.config, &written);
            if let Err(err) = restore_written_sources_in_answer(&mut app_config, app_state, &sources_file_path).await {
                error!("Failed to read source.yml '{sources_file_path}': {err}");
                return internal_server_error!();
            }
            if let Err(err) = prepare_sources_batch(&mut app_config.sources, false).await {
                error!("Failed to prepare sources batch: {err}");
                internal_server_error!()
            } else if let Err(err) = prepare_users(&mut app_config, &app_state.app_config).await {
                error!("Failed to prepare users: {err}");
                internal_server_error!()
            } else {
                finish_config_response(
                    app_state,
                    app_config,
                    permissions,
                    &main_revision,
                    &sources_revision,
                    &api_proxy_revision,
                )
            }
        }
        Err(err) => {
            error!("Failed to read config files: {err}");
            internal_server_error!()
        }
    }
}

pub(super) async fn config_unprotected(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    get_config_common(&app_state, None).await
}

pub(super) async fn config(
    AuthBearer(token): AuthBearer,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let Some(permissions) = decode_permissions(&app_state, &token).await else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    if !has_any_permission(
        permissions,
        &[
            Permission::ConfigRead,
            Permission::SourceRead,
            Permission::UserRead,
            Permission::UserWrite,
            Permission::PlaylistRead,
            Permission::PlaylistWrite,
        ],
    ) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }

    get_config_common(&app_state, Some(permissions)).await
}
