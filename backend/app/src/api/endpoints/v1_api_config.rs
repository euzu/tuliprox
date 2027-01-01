use crate::{
    api::{
        api_utils::{internal_server_error, try_unwrap_body},
        auth_middleware::permission_layer,
        config_file::{ConfigFile, CONFIG_SOURCES_SAVE_LOCK},
        model::AppState,
    },
    auth::AuthBearer,
    config_loader::{
        persist_messaging_templates, plans_file_path, prepare_sources_batch, prepare_users,
        read_api_proxy_file_with_templates_allowing_duplicate_subsonic_passwords, read_plans_file, save_plans,
    },
    iptv::xtream::{get_xtream_stream_url_base, xtream_login},
    model::{
        recording_reload_outcome, validate_library_paths_from_dto, ApiProxyConfig, InputSource, RecordingReloadOutcome,
        SourcesConfig, UserPlan,
    },
    utils::request::download_text_content,
};
use axum::{
    http::{
        header::{CACHE_CONTROL, IF_MATCH},
        HeaderMap, HeaderName, HeaderValue, StatusCode,
    },
    response::IntoResponse,
    Router,
};
use log::{error, warn};
use serde_json::json;
use shared::{
    error::TuliproxError,
    model::{
        permission::{Permission, PermissionSet},
        resolve_scan_directory_names_lenient, ApiProxyConfigDto, ApiProxyServerInfoDto, ConfigDto, ConfigTargetDto,
        ConfigType, EventMessage, InputFetchMethod, LibraryDirectoryInfoDto, PlansConfigDto, PlaylistUpdateScopeDto,
        ProviderAccountInfoDto, SourcesConfigDto, XtreamLoginRequest,
    },
    utils::{
        parse_provider_scheme_url_parts, HEADER_CONFIG_API_PROXY_REVISION, HEADER_CONFIG_MAIN_REVISION,
        HEADER_CONFIG_SOURCES_REVISION, HEADER_IF_MATCH, HEADER_PLAYLIST_SCOPE_REVISION, PROVIDER_SCHEME_PREFIX,
    },
};
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
};

pub(in crate::api::endpoints) fn file_revision_from_bytes(bytes: &[u8]) -> String {
    blake3::hash(bytes).to_hex().to_string()
}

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

async fn roll_back_sources_after_update_failure(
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

async fn read_file_revision(path: &str) -> Result<String, std::io::Error> {
    match tokio::fs::read(path).await {
        Ok(bytes) => Ok(file_revision_from_bytes(&bytes)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok("missing".to_string()),
        Err(err) => Err(err),
    }
}

fn response_with_revision_header(
    mut response: axum::response::Response,
    revision_header: &'static str,
    revision: &str,
) -> axum::response::Response {
    let Ok(header_name) = HeaderName::try_from(revision_header) else {
        return response;
    };
    let Ok(header_value) = HeaderValue::from_str(revision) else {
        return response;
    };
    response.headers_mut().insert(header_name, header_value);
    response
}

fn require_matching_revision(
    headers: &HeaderMap,
    current_revision: &str,
    revision_header: &'static str,
    file_label: &str,
) -> Option<axum::response::Response> {
    let if_match = headers.get(IF_MATCH).and_then(|value| value.to_str().ok()).map(str::trim);
    let Some(if_match) = if_match.filter(|value| !value.is_empty()) else {
        let response = (
            StatusCode::PRECONDITION_REQUIRED,
            axum::Json(json!({
                "error": format!("Missing required '{}' header for {file_label}", HEADER_IF_MATCH)
            })),
        )
            .into_response();
        return Some(response_with_revision_header(response, revision_header, current_revision));
    };
    if if_match != current_revision {
        let response = (
            StatusCode::CONFLICT,
            axum::Json(json!({
                "error": format!("{file_label} changed on server. Reload configuration and retry save."),
            })),
        )
            .into_response();
        return Some(response_with_revision_header(response, revision_header, current_revision));
    }
    None
}

fn has_any_permission(permissions: PermissionSet, required: &[Permission]) -> bool {
    required.iter().any(|permission| permissions.contains(*permission))
}

/// The permissions this token may act with *right now*.
///
/// The claim alone is a snapshot from mint time, so a revoked group permission
/// kept filtering config in until the token expired. Intersecting with the live
/// grant makes a revocation immediate without ever widening a token beyond what
/// it was issued with.
async fn decode_permissions(app_state: &Arc<AppState>, token: &str) -> Option<PermissionSet> {
    let claims = crate::api::auth_middleware::authenticate(app_state, token).await.ok()?;
    Some(crate::api::auth_middleware::effective_permissions(app_state, &claims))
}

/// Reduces a server entry to the name a user record may reference.
///
/// User records reference a server by name only, so this is all a caller
/// handling users needs. Protocol, host, port, path and timezone describe
/// internal infrastructure and must not leave the server without `ConfigRead`.
fn sanitize_server_names_only(server: &ApiProxyServerInfoDto) -> ApiProxyServerInfoDto {
    ApiProxyServerInfoDto { name: server.name.clone(), ..Default::default() }
}

fn filter_api_proxy_by_permissions(api_proxy: &mut ApiProxyConfigDto, permissions: PermissionSet) {
    if !permissions.contains(Permission::ConfigRead) {
        if permissions.contains(Permission::UserRead) || permissions.contains(Permission::UserWrite) {
            api_proxy.server = api_proxy.server.iter().map(sanitize_server_names_only).collect();
        } else {
            api_proxy.server.clear();
        }
        api_proxy.use_user_db = false;
        api_proxy.auth_error_status = ApiProxyConfigDto::default().auth_error_status;
    }
    if !permissions.contains(Permission::UserRead) {
        api_proxy.user.clear();
    }
}

/// Reduces a target to the identity a user record may reference.
///
/// User records reference a target by name; the id is kept so the UI can key
/// rows. Every other field (filter, output, mappings, ...) is target
/// configuration and must not leave the server without `SourceRead`.
fn sanitize_target_identity_only(target: &ConfigTargetDto) -> ConfigTargetDto {
    ConfigTargetDto { id: target.id, name: target.name.clone(), ..Default::default() }
}

fn filter_app_config_by_permissions(
    app_config: &mut shared::model::AppConfigDto,
    permissions: Option<PermissionSet>,
    live_subsonic_enabled: bool,
    live_music_enabled: bool,
) {
    // The flags mirror the running service, not the saved file. The
    // saved block stays for the config editor. Music usable means
    // the Web UI or the REST switch serves music; the per-user
    // scrobbling control follows it so turning REST off cannot
    // hide the disconnect for a Web connection that still forwards.
    app_config.subsonic_enabled = live_subsonic_enabled;
    app_config.music_enabled = live_music_enabled || live_subsonic_enabled;
    // Unconditional: `config.yml` goes out in full to anyone with
    // `ConfigRead`, which included the Telegram bot token, the Pushover
    // credentials and any `Authorization` header on the REST channel.
    // `save_config_main` puts a returned mask back, so the round-trip is
    // lossless.
    if let Some(messaging) = app_config.config.messaging.as_mut() {
        messaging.redact_secrets();
    }
    // Same unconditional rule for the Last.fm credentials: a literal
    // value is masked, an `${env:VAR}` reference stays visible.
    if let Some(subsonic) = app_config.config.subsonic.as_mut() {
        subsonic.scrobbling.lastfm.redact_secrets();
        subsonic.artist_images.redact_secrets();
    }
    if let Some(auth) = app_config.config.web_ui.as_mut().and_then(|web_ui| web_ui.auth.as_mut()) {
        auth.redact_secrets();
    }
    if let Some(reverse_proxy) = app_config.config.reverse_proxy.as_mut() {
        reverse_proxy.redact_secrets();
    }
    // And the same rule for a redirect signing secret: literals are masked,
    // an `${env:VAR}` reference stays visible. `save_config_sources` puts a
    // returned mask back from the stored value.
    for input in &mut app_config.sources.inputs {
        if let Some(signing) = input.options.as_mut().and_then(|options| options.redirect_signing.as_mut()) {
            signing.redact_secret_with_tag(signing_secret_tag);
        }
    }
    // The source editor selects scan directories by name, so a
    // `SourceRead` holder gets the names (and content types) even
    // when the config itself stays masked. Paths never ride along.
    // Without web auth every caller may read the config, so the
    // names ride along like with `SourceRead`.
    let can_read_directories = match &permissions {
        None => true,
        Some(permissions) => permissions.contains(Permission::SourceRead),
    };
    if can_read_directories {
        app_config.library_directories = app_config.config.library.as_ref().map_or_else(Vec::new, |library| {
            let names = resolve_scan_directory_names_lenient(&library.scan_directories);
            library
                .scan_directories
                .iter()
                .zip(names)
                .map(|(dir, name)| LibraryDirectoryInfoDto { name, content_type: dir.content_type })
                .collect()
        });
    } else {
        app_config.library_directories.clear();
    }

    if let Some(permissions) = permissions {
        if !permissions.contains(Permission::ConfigRead) {
            app_config.config = ConfigDto::default();
        }

        if !permissions.contains(Permission::SourceRead) {
            app_config.mappings = None;
            app_config.templates = None;
            let can_read_targets = permissions.contains(Permission::UserRead)
                || permissions.contains(Permission::UserWrite)
                || permissions.contains(Permission::PlaylistRead)
                || permissions.contains(Permission::PlaylistWrite);
            if can_read_targets {
                app_config.sources.inputs.clear();
                app_config.sources.provider = None;
                app_config.sources.epg_sources = None;
                app_config.sources.templates = None;
                for source in &mut app_config.sources.sources {
                    source.inputs.clear();
                    source.targets = source.targets.iter().map(sanitize_target_identity_only).collect();
                }
            } else {
                app_config.sources = SourcesConfigDto::default();
            }
        }

        if let Some(api_proxy) = app_config.api_proxy.as_mut() {
            filter_api_proxy_by_permissions(api_proxy, permissions);
        }
    }
}

pub(in crate::api::endpoints) async fn intern_save_config_api_proxy(
    backup_dir: &str,
    api_proxy: &ApiProxyConfigDto,
    file_path: &str,
) -> Option<TuliproxError> {
    match crate::config_loader::save_api_proxy_preserving_env(file_path, backup_dir, api_proxy).await {
        Ok(()) => {}
        Err(err) => {
            error!("Failed to save api-proxy.yml {err}");
            return Some(err);
        }
    }
    None
}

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

/// The existing inputs must still find every directory they select
/// in the proposed library config. Names come from the same DTO
/// conversion the loader uses, derived names included. The inputs
/// come from the persisted sources file, not the live snapshot: with
/// hot reload off the snapshot can lag the file, and only the file
/// pair must stay loadable.
async fn validate_library_input_directories(app_state: &Arc<AppState>, cfg: &ConfigDto) -> Result<(), TuliproxError> {
    let proposed = cfg
        .library
        .as_ref()
        .map(|dto| {
            // Resolve env references like the file readers do, so an
            // incoming placeholder name or path matches the resolved
            // selection of a persisted input. The dto that gets
            // saved keeps the placeholder.
            let mut dto = dto.clone();
            for dir in &mut dto.scan_directories {
                dir.name.clone_from(&tuliprox_core::utils::resolve_env_var(&dir.name));
                dir.path.clone_from(&tuliprox_core::utils::resolve_env_var(&dir.path));
            }
            tuliprox_core::model::LibraryConfig::from(&dto).scan_directories
        })
        .unwrap_or_default();
    let inputs = persisted_source_inputs(app_state).await?;
    tuliprox_core::model::validate_input_directories(&inputs, &proposed)
}

/// True only when the path is confirmed missing. A present path
/// and a failed probe both count as not missing, so a caller falls
/// back to the live snapshot only on a confirmed missing file; a
/// permission or traversal error rejects instead.
async fn confirmed_missing(path: &Path) -> bool { matches!(tokio::fs::try_exists(path).await, Ok(false)) }

/// The inputs of the sources file on disk, read with the same
/// `${env:...}` resolution the config loader uses, so an env-named
/// selection matches a literal directory name. The file is parsed
/// without preparing it: only the inputs' names and directory
/// selections are needed here, and preparing would reject target
/// filters that use templates from `template.yml`, which this read
/// does not supply. The directory selections still get the prepare
/// trim-and-drop-empty normalization, so an untrimmed selection
/// matches the directory name it meant. Falls back to the live snapshot only when the
/// file is confirmed missing, so a first save before any sources
/// file was written keeps the old behavior. Any other read or
/// parse failure rejects the save: judging against a lagging
/// snapshot could persist a pair the next load refuses.
async fn persisted_source_inputs(
    app_state: &Arc<AppState>,
) -> Result<Vec<Arc<tuliprox_core::model::ConfigInput>>, TuliproxError> {
    let sources_file = app_state.app_config.paths.load().sources_file_path.clone();
    if !sources_file.is_empty() {
        match crate::config_loader::parse_sources_file_from_path(Path::new(&sources_file), true).await {
            Ok(mut dto) => {
                for input in &mut dto.inputs {
                    input.normalize_directories();
                }
                return Ok(dto.inputs.iter().map(tuliprox_core::model::ConfigInput::from).map(Arc::new).collect());
            }
            Err(err) => {
                if !confirmed_missing(Path::new(&sources_file)).await {
                    // Never rewrite the counterpart; reject and
                    // leave both files unchanged.
                    return Err(TuliproxError::Config(format!(
                        "Failed to read the persisted sources file '{sources_file}': {err}"
                    )));
                }
            }
        }
    }
    Ok(app_state.app_config.sources.load().inputs.clone())
}

/// The directory names of the incoming sources must exist in the
/// persisted main config, not only in the live snapshot (see
/// [`validate_library_input_directories`]).
async fn validate_sources_against_persisted_config(
    app_state: &Arc<AppState>,
    sources: &SourcesConfigDto,
) -> Result<(), TuliproxError> {
    let persisted = persisted_library_scan_directories(app_state).await?;
    let inputs: Vec<Arc<tuliprox_core::model::ConfigInput>> = sources
        .inputs
        .iter()
        .map(|dto| {
            // The validation copy resolves env references with the
            // same resolver the file readers use, so a placeholder
            // selection matches the directory it names on load. The
            // dto that gets saved keeps the placeholder.
            let mut dto = dto.clone();
            for name in &mut dto.directories {
                *name = tuliprox_core::utils::resolve_env_var(name);
            }
            dto.normalize_directories();
            Arc::new(tuliprox_core::model::ConfigInput::from(&dto))
        })
        .collect();
    tuliprox_core::model::validate_input_directories(&inputs, &persisted)
}

/// The scan directories of the main config file on disk, read with
/// the same `${env:...}` resolution the config loader uses, with
/// the same missing-only fallback and reject-on-error rule as
/// [`persisted_source_inputs`].
async fn persisted_library_scan_directories(
    app_state: &Arc<AppState>,
) -> Result<Vec<tuliprox_core::model::LibraryScanDirectory>, TuliproxError> {
    let config_file = app_state.app_config.paths.load().config_file_path.clone();
    if !config_file.is_empty() {
        let read_path = config_file.clone();
        // The env-resolving reader is the one `read_config_file`
        // runs with `resolve_env` set; the file itself is only read.
        let failure =
            match tokio::task::spawn_blocking(move || crate::config_loader::read_config_file(&read_path, true, false))
                .await
            {
                Ok(Ok(dto)) => {
                    // The runtime copy gets the same preparation as at
                    // startup; the persisted DTO keeps its relative
                    // paths. Preparing a disabled library leaves the
                    // raw paths, exactly as startup does.
                    let mut library = dto.library.as_ref().map(tuliprox_core::model::LibraryConfig::from);
                    if let Some(library) = library.as_mut() {
                        // Resolve the persisted DTO's own storage
                        // directory with the startup home/default
                        // rules: with hot reload off the live snapshot
                        // can still carry the previous directory.
                        let home_path = app_state.app_config.paths.load().home_path.clone();
                        let storage_dir = tuliprox_core::model::resolve_storage_directory(
                            dto.storage_dir.as_deref().unwrap_or_default(),
                            &home_path,
                        );
                        library.prepare(&storage_dir)?;
                    }
                    return Ok(library.map_or_else(Vec::new, |library| library.scan_directories));
                }
                Ok(Err(err)) => Some(err.to_string()),
                Err(join_err) => Some(join_err.to_string()),
            };
        if let Some(message) = failure {
            if !confirmed_missing(Path::new(&config_file)).await {
                return Err(TuliproxError::Config(format!(
                    "Failed to read the persisted config file '{config_file}': {message}"
                )));
            }
        }
    }
    let config = app_state.app_config.config.load();
    Ok(config.library.as_ref().map_or_else(Vec::new, |library| library.scan_directories.clone()))
}

/// Points the live scan directories at the persisted ones when the
/// persisted main config is ahead of the live snapshot (hot reload
/// off). The sources reload validates against the live snapshot, so
/// without this a sources save that selects a just-added directory
/// passes the persisted check above and then rolls back anyway.
async fn sync_live_scan_directories_from_persisted(app_state: &Arc<AppState>) -> Result<bool, TuliproxError> {
    let persisted = persisted_library_scan_directories(app_state).await?;
    let live = app_state.app_config.config.load();
    let live_directories: &[tuliprox_core::model::LibraryScanDirectory] =
        live.library.as_ref().map_or(&[], |library| library.scan_directories.as_slice());
    if live_directories == persisted.as_slice() {
        return Ok(false);
    }
    app_state.app_config.config.rcu(|current| {
        let mut next = (**current).clone();
        if let Some(library) = next.library.as_mut() {
            library.scan_directories.clone_from(&persisted);
        } else {
            let mut library = tuliprox_core::model::LibraryConfig::from(&shared::model::LibraryConfigDto::default());
            library.scan_directories.clone_from(&persisted);
            next.library = Some(library);
        }
        Arc::new(next)
    });
    Ok(true)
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

/// Put the `plugins.repositories` and `plugins.plugins` of the stored file over
/// `incoming`. Neither is edited on the config page, which holds a copy read with
/// `${env:VAR}` resolved: saving that copy would write a resolved url or secret
/// into `config.yml`, and a stale copy would undo a marketplace or plugin change.
fn restore_written_plugin_lists(incoming: &mut ConfigDto, written: &ConfigDto) {
    let Some(written) = written.plugins.as_ref() else {
        return;
    };
    if written.repositories.is_empty() && written.plugins.is_empty() && incoming.plugins.is_none() {
        return;
    }
    let plugins = incoming.plugins.get_or_insert_with(Default::default);
    plugins.repositories.clone_from(&written.repositories);
    plugins.plugins.clone_from(&written.plugins);
}

/// Put the written scrobbling values over the env-resolved copy for
/// reading: an `${env:VAR}` reference stays a reference on the page,
/// so a later save cannot write the resolved value into `config.yml`.
/// Literal credentials arrive resolved and the permission filter
/// masks them right after.
fn restore_written_scrobbling(incoming: &mut ConfigDto, written: &ConfigDto) {
    let (Some(incoming), Some(written)) = (incoming.subsonic.as_mut(), written.subsonic.as_ref()) else {
        return;
    };
    if is_env_reference(written.scrobbling.listenbrainz.api_url.trim()) {
        incoming.scrobbling.listenbrainz.api_url.clone_from(&written.scrobbling.listenbrainz.api_url);
    }
    for (incoming_value, written_value) in [
        (&mut incoming.scrobbling.lastfm.api_key, &written.scrobbling.lastfm.api_key),
        (&mut incoming.scrobbling.lastfm.api_secret, &written.scrobbling.lastfm.api_secret),
        (&mut incoming.artist_images.theaudiodb_api_key, &written.artist_images.theaudiodb_api_key),
        (&mut incoming.artist_images.fanart_api_key, &written.artist_images.fanart_api_key),
    ] {
        if let Some(written_secret) = written_value {
            if is_env_reference(written_secret.trim()) {
                *incoming_value = Some(written_secret.clone());
            }
        }
    }
}

/// Puts `${env:VAR}` back into a filter that is the written one with its values filled in, so neither the page nor
/// the file gets the value. An edited filter passes through untouched.
fn restore_written_filters(incoming: &mut ConfigDto, written: &ConfigDto) {
    fn filters(config: &mut ConfigDto) -> [Option<&mut Option<String>>; 2] {
        let history = config.reverse_proxy.as_mut().and_then(|proxy| proxy.stream_history.as_mut());
        [
            history.map(|history| &mut history.filter),
            config.web_player.as_mut().map(|player| &mut player.progress_filter),
        ]
    }
    let mut written = written.clone();
    for (incoming, written) in filters(incoming).into_iter().zip(filters(&mut written)) {
        if let (Some(incoming), Some(written)) = (incoming, written) {
            if written.as_deref().is_some_and(|text| {
                text.contains("${env:")
                    && incoming.as_deref().map(str::trim) == Some(tuliprox_core::utils::resolve_env_var(text).trim())
            }) {
                *incoming = written.take();
            }
        }
    }
}

/// Restores stored scrobbling secrets on a save where the page sends
/// them back masked, and keeps a written `${env:VAR}` reference when
/// a client echoes its resolved value back. A genuinely edited value
/// passes through untouched.
fn restore_subsonic_secrets_from_written(incoming: &mut ConfigDto, written: &ConfigDto) {
    let (Some(incoming), Some(written)) = (incoming.subsonic.as_mut(), written.subsonic.as_ref()) else {
        return;
    };
    let url = &mut incoming.scrobbling.listenbrainz.api_url;
    if is_env_reference(written.scrobbling.listenbrainz.api_url.trim())
        && *url == tuliprox_core::utils::resolve_env_var(&written.scrobbling.listenbrainz.api_url)
    {
        url.clone_from(&written.scrobbling.listenbrainz.api_url);
    }
    for (incoming_value, written_value) in [
        (&mut incoming.scrobbling.lastfm.api_key, &written.scrobbling.lastfm.api_key),
        (&mut incoming.scrobbling.lastfm.api_secret, &written.scrobbling.lastfm.api_secret),
        (&mut incoming.artist_images.theaudiodb_api_key, &written.artist_images.theaudiodb_api_key),
        (&mut incoming.artist_images.fanart_api_key, &written.artist_images.fanart_api_key),
    ] {
        let Some(written_secret) = written_value else {
            continue;
        };
        let echoes_resolved = is_env_reference(written_secret.trim())
            && incoming_value.as_deref() == Some(tuliprox_core::utils::resolve_env_var(written_secret).as_str());
        let sends_mask = incoming_value.as_deref().is_some_and(|value| value.trim() == shared::model::REDACTED_SECRET);
        // A blank stored value is nothing to restore; the mask stays and is refused.
        if echoes_resolved || (sends_mask && !written_secret.trim().is_empty()) {
            *incoming_value = Some(written_secret.clone());
        }
    }
}

/// The first secret of the config that still holds the mask.
fn masked_field_without_stored_value(cfg: &ConfigDto) -> Option<&'static str> {
    let is_mask = |value: &str| value.trim() == shared::model::REDACTED_SECRET;
    let subsonic = cfg.subsonic.as_ref().is_some_and(|subsonic| {
        let lastfm = &subsonic.scrobbling.lastfm;
        let images = &subsonic.artist_images;
        [&lastfm.api_key, &lastfm.api_secret, &images.theaudiodb_api_key, &images.fanart_api_key]
            .into_iter()
            .any(|value| value.as_deref().is_some_and(is_mask))
    });
    let jwt = cfg.web_ui.as_ref().and_then(|ui| ui.auth.as_ref()).is_some_and(|auth| is_mask(&auth.secret));
    let rewrite = cfg.reverse_proxy.as_ref().is_some_and(|proxy| is_mask(&proxy.rewrite_secret));
    let messaging = cfg.messaging.as_ref().is_some_and(shared::model::MessagingConfigDto::has_redacted_secret);
    [
        (subsonic, "a subsonic secret"),
        (messaging, "a messaging secret"),
        (jwt, "web_ui.auth.secret"),
        (rewrite, "reverse_proxy.rewrite_secret"),
    ]
    .into_iter()
    .find_map(|(masked, field)| masked.then_some(field))
}

/// Visits the text of every checked field that holds a reference, with the name of the field.
fn for_each_checked_field_ref(cfg: &mut ConfigDto, mut visit: impl FnMut(&'static str, &mut String)) {
    let mut visit = |field: &'static str, text: &mut String| {
        if text.contains("${env:") {
            visit(field, text);
        }
    };
    if let Some(reverse_proxy) = cfg.reverse_proxy.as_mut() {
        visit("reverse_proxy.rewrite_secret", &mut reverse_proxy.rewrite_secret);
        for entry in reverse_proxy.trusted_proxies.iter_mut().flatten() {
            visit("reverse_proxy.trusted_proxies", entry);
        }
    }
    if let Some(proxy) = cfg.proxy.as_mut() {
        visit("proxy.url", &mut proxy.url);
    }
    for url in cfg.proxies.iter_mut().flatten().filter_map(|proxy| proxy.url.as_mut()) {
        visit("proxies.url", url);
    }
}

/// Resolves the references of the fields that are checked on a save.
fn resolve_checked_field_refs(cfg: &mut ConfigDto) {
    for_each_checked_field_ref(cfg, |_, text| *text = tuliprox_core::utils::resolve_env_var(text));
}

fn restore_trusted_proxy_refs(written_entries: &[String]) -> Option<Vec<String>> {
    let mut seen = HashSet::new();
    let mut restored = Vec::new();
    for written_entry in written_entries {
        if written_entry.contains("${env:") && tuliprox_core::utils::resolve_env_var(written_entry).trim().is_empty() {
            restored.push(written_entry.clone());
            continue;
        }
        let resolved = tuliprox_core::utils::resolve_env_var(written_entry);
        let Some(canonical) = shared::model::canonical_trusted_proxy(resolved.trim()) else {
            continue;
        };
        if !seen.insert(canonical.clone()) {
            continue;
        }
        let preferred_ref = written_entries.iter().find(|candidate| {
            candidate.contains("${env:")
                && shared::model::canonical_trusted_proxy(tuliprox_core::utils::resolve_env_var(candidate).trim())
                    .as_deref()
                    == Some(canonical.as_str())
        });
        restored.push(preferred_ref.cloned().unwrap_or(canonical));
    }
    (!restored.is_empty()).then_some(restored)
}

/// Puts the reference text of the checked fields back into the prepared
/// copy, so the copy that gets saved is prepared everywhere else and
/// keeps the references in these fields.
fn restore_checked_field_refs(prepared: &mut ConfigDto, written: &ConfigDto) {
    if let (Some(prepared_proxy), Some(written_proxy)) =
        (prepared.reverse_proxy.as_mut(), written.reverse_proxy.as_ref())
    {
        if written_proxy.rewrite_secret.contains("${env:") {
            prepared_proxy.rewrite_secret.clone_from(&written_proxy.rewrite_secret);
        }
        if let Some(written_entries) = written_proxy.trusted_proxies.as_ref() {
            prepared_proxy.trusted_proxies = restore_trusted_proxy_refs(written_entries);
        }
    }
    if let (Some(prepared_proxy), Some(written_proxy)) = (prepared.proxy.as_mut(), written.proxy.as_ref()) {
        if written_proxy.url.contains("${env:") {
            prepared_proxy.url.clone_from(&written_proxy.url);
        }
    }
    if let (Some(proxies), Some(written_proxies)) = (prepared.proxies.as_mut(), written.proxies.as_ref()) {
        for (proxy, written_proxy) in proxies.iter_mut().zip(written_proxies) {
            if let (Some(url), Some(written_url)) = (proxy.url.as_mut(), written_proxy.url.as_ref()) {
                if written_url.contains("${env:") {
                    url.clone_from(written_url);
                }
            }
        }
    }
}

/// The answer for a config that fails its preparation. With a valid value in place of every reference the error is
/// about something the user typed and can be shown. Otherwise a reference is wrong and only its field is named.
fn prepare_error_answer(cfg: &ConfigDto) -> String {
    let valid_text = |field: &str| match field {
        "reverse_proxy.rewrite_secret" => "00112233445566778899aabbccddeeff".to_string(),
        "reverse_proxy.trusted_proxies" => "127.0.0.1".to_string(),
        _ => "http://127.0.0.1:8080".to_string(),
    };
    let mut typed = cfg.clone();
    let mut fields = Vec::new();
    for_each_checked_field_ref(&mut typed, |field, text| {
        *text = valid_text(field);
        fields.push(field);
    });
    if let Err(err) = typed.prepare(false) {
        return err.to_string();
    }
    for (wrong, name) in fields.iter().enumerate() {
        let mut candidate = cfg.clone();
        let mut index = 0;
        for_each_checked_field_ref(&mut candidate, |field, text| {
            *text = if index == wrong { tuliprox_core::utils::resolve_env_var(text) } else { valid_text(field) };
            index += 1;
        });
        if candidate.prepare(false).is_err() {
            return format!("The value behind the reference in {name} is not valid");
        }
    }
    "The values behind the references are not valid together".to_string()
}

fn is_env_reference(text: &str) -> bool {
    shared::utils::CONSTANTS.re_env_var.find(text).is_some_and(|found| found.start() == 0 && found.end() == text.len())
}

fn mask_unresolved_plugin_config(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => map.values_mut().for_each(mask_unresolved_plugin_config),
        serde_json::Value::Array(items) => items.iter_mut().for_each(mask_unresolved_plugin_config),
        serde_json::Value::String(text) if is_env_reference(text) => {}
        serde_json::Value::String(_) => {
            *value = serde_json::Value::String(shared::model::REDACTED_SECRET.to_string());
        }
        _ => {}
    }
}

fn restore_redacted_secrets(incoming: &mut serde_json::Value, stored: &serde_json::Value) {
    match (incoming, stored) {
        (serde_json::Value::Object(in_map), serde_json::Value::Object(st_map)) => {
            for (k, v) in in_map.iter_mut() {
                if let Some(st_val) = st_map.get(k) {
                    restore_redacted_secrets(v, st_val);
                }
            }
        }
        (serde_json::Value::Array(in_arr), serde_json::Value::Array(st_arr)) => {
            for (i, v) in in_arr.iter_mut().enumerate() {
                if let Some(st_val) = st_arr.get(i) {
                    restore_redacted_secrets(v, st_val);
                }
            }
        }
        (val @ serde_json::Value::String(_), st_val) if val.as_str() == Some(shared::model::REDACTED_SECRET) => {
            *val = st_val.clone();
        }
        _ => {}
    }
}

fn value_contains_redacted_secret(val: &serde_json::Value) -> bool {
    match val {
        serde_json::Value::String(s) if s == shared::model::REDACTED_SECRET => true,
        serde_json::Value::Object(map) => map.values().any(value_contains_redacted_secret),
        serde_json::Value::Array(arr) => arr.iter().any(value_contains_redacted_secret),
        _ => false,
    }
}

/// Puts the signing secret back as written into the resolved copy that goes out, so an
/// `${env:VAR}` reference stays a reference; filtering masks a literal afterwards.
/// Puts the written signing secrets and plugin configs of `source.yml`
/// into the answer config and masks the literal plugin config values. A
/// missing file counts as no written values; a file that exists and cannot
/// be read is an error, so resolved secrets never reach the answer.
async fn restore_written_sources_in_answer(
    app_config: &mut shared::model::AppConfigDto,
    app_state: &Arc<AppState>,
    sources_file_path: &str,
) -> Result<(), TuliproxError> {
    let read_path = sources_file_path.to_string();
    let written_sources = tokio::task::spawn_blocking(move || {
        crate::config_loader::read_sources_file_with_written_sections(Path::new(&read_path))
    })
    .await;
    let written_sources = match written_sources {
        Ok(Ok(written_sources)) => written_sources,
        Ok(Err(err)) => {
            if sources_file_path.is_empty() || confirmed_missing(Path::new(sources_file_path)).await {
                return Ok(());
            }
            return Err(err);
        }
        Err(err) => return Err(TuliproxError::Config(err.to_string())),
    };
    restore_written_signing_secrets(&mut app_config.sources, &written_sources);
    mask_sources_plugin_config(&mut app_config.sources, &written_sources, |id| {
        #[cfg(feature = "plugins")]
        {
            app_state.plugins.as_ref().and_then(|p| p.input_form_secret_paths(id))
        }
        #[cfg(not(feature = "plugins"))]
        {
            let _ = id;
            None
        }
    });
    Ok(())
}

fn restore_written_signing_secrets(
    read: &mut shared::model::SourcesConfigDto,
    written: &shared::model::SourcesConfigDto,
) {
    for input in &mut read.inputs {
        let secret = written
            .inputs
            .iter()
            .find(|candidate| candidate.name == input.name)
            .and_then(|candidate| candidate.options.as_ref())
            .and_then(|options| options.redirect_signing.as_ref())
            .map(|signing| signing.secret.clone());
        if let (Some(secret), Some(signing)) =
            (secret, input.options.as_mut().and_then(|options| options.redirect_signing.as_mut()))
        {
            signing.secret = secret;
        }
    }
}

/// Tells masked signing secrets apart without revealing them: the key is random and stays in this process.
fn signing_secret_tag(secret: &str) -> String {
    static KEY: std::sync::LazyLock<[u8; 32]> = std::sync::LazyLock::new(rand::random);
    blake3::keyed_hash(&KEY, secret.as_bytes()).to_hex()[..16].to_string()
}

/// Puts the stored signing secret back when the client returned the mask unchanged. The tag of the
/// mask finds the secret, so an input that was renamed or moved keeps its own. A mask without a tag
/// falls back to the input name.
fn restore_signing_secrets(
    incoming: &mut shared::model::SourcesConfigDto,
    stored: &shared::model::SourcesConfigDto,
) -> Result<(), String> {
    for input in &mut incoming.inputs {
        let Some(signing) = input.options.as_mut().and_then(|options| options.redirect_signing.as_mut()) else {
            continue;
        };
        if !signing.secret_is_redacted() {
            continue;
        }
        let stored_secret = stored
            .inputs
            .iter()
            .filter_map(|candidate| {
                let secret = &candidate.options.as_ref()?.redirect_signing.as_ref()?.secret;
                Some((&candidate.name, secret))
            })
            .find(|(name, secret)| match signing.redaction_tag() {
                Some(tag) => signing_secret_tag(secret) == tag,
                None => **name == input.name,
            })
            .map(|(_, secret)| secret.clone());
        match stored_secret {
            Some(secret) => signing.restore_secret(&secret),
            None => return Err(redacted_secret_error(&input.name)),
        }
    }
    Ok(())
}

/// Puts the stored value back for every input-form secret the client sent masked.
/// `secret_paths` names the secret paths of a plugin's input form when known.
fn merge_sources_plugin_config(
    incoming: &mut shared::model::SourcesConfigDto,
    stored: &shared::model::SourcesConfigDto,
    secret_paths: impl Fn(&str) -> Option<Vec<String>>,
) -> Result<(), String> {
    for input in &mut incoming.inputs {
        if let Some(plugin_id) = input.plugin.as_deref() {
            let stored_plugin_input = stored.inputs.iter().find(|i| i.name == input.name && i.plugin == input.plugin);
            if stored_plugin_input.is_none() && input.plugin_config.values().any(value_contains_redacted_secret) {
                return Err(redacted_secret_error(&input.name));
            }
            let stored_val = match stored_plugin_input {
                Some(si) => serde_json::Value::Object(si.plugin_config.clone()),
                None => serde_json::Value::Object(serde_json::Map::new()),
            };
            let mut input_val = serde_json::Value::Object(input.plugin_config.clone());
            let metadata = secret_paths(plugin_id);
            match metadata {
                #[cfg(feature = "plugins")]
                Some(paths) => {
                    let literals = tuliprox_plugins::merge_secrets(&mut input_val, &stored_val, &paths);
                    for literal in literals {
                        log::warn!("{}: {}", input.name, tuliprox_plugins::literal_secret_warning(&literal));
                    }
                    // Values masked while the form metadata was unavailable.
                    restore_redacted_secrets(&mut input_val, &stored_val);
                }
                #[cfg(not(feature = "plugins"))]
                Some(_) => {}
                None => {
                    restore_redacted_secrets(&mut input_val, &stored_val);
                }
            }
            if let serde_json::Value::Object(m) = input_val {
                input.plugin_config = m;
            }
        }

        if input.plugin_config.values().any(value_contains_redacted_secret) {
            return Err(redacted_secret_error(&input.name));
        }
    }
    Ok(())
}

fn redacted_secret_error(input: &str) -> String {
    format!(
        "Cannot save input '{input}': contains redacted secret with no stored value to restore from; please re-enter the secret"
    )
}

/// The input-form secrets of every plugin input masked, from the values as
/// written in `source.yml` (an `${env:VAR}` reference stays visible).
fn mask_sources_plugin_config(
    sources: &mut shared::model::SourcesConfigDto,
    written: &shared::model::SourcesConfigDto,
    secret_paths: impl Fn(&str) -> Option<Vec<String>>,
) {
    for input in &mut sources.inputs {
        let Some(plugin_id) = input.plugin.as_deref() else {
            continue;
        };
        if let Some(stored_input) = written.inputs.iter().find(|i| i.name == input.name && i.plugin == input.plugin) {
            input.plugin_config.clone_from(&stored_input.plugin_config);
        }
        let metadata = secret_paths(plugin_id);
        match metadata {
            #[cfg(feature = "plugins")]
            Some(paths) => {
                if !paths.is_empty() {
                    let val = serde_json::Value::Object(input.plugin_config.clone());
                    let (masked_val, _) = tuliprox_plugins::mask_settings(&val, &paths);
                    if let serde_json::Value::Object(m) = masked_val {
                        input.plugin_config = m;
                    }
                }
            }
            #[cfg(not(feature = "plugins"))]
            Some(_) => {}
            None => {
                for val in input.plugin_config.values_mut() {
                    mask_unresolved_plugin_config(val);
                }
            }
        }
    }
}

/// The filters of the main config use templates, so they are compiled here and not by `prepare`. `${env:VAR}`
/// is replaced like the file reader does it. The answer is the config with its filters.
async fn compile_config_filters(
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

fn apply_config_filters(app_state: &Arc<AppState>, saved: &crate::model::Config) {
    let history = saved.reverse_proxy.as_ref().and_then(|proxy| proxy.stream_history.as_ref());
    app_state.connection_manager.set_history_filter(history.and_then(|history| history.filter.clone()));
    app_state.app_config.config.rcu(|current| {
        let mut next = current.as_ref().clone();
        next.copy_filters_from(saved);
        Arc::new(next)
    });
}

#[allow(clippy::too_many_lines)]
async fn save_config_main(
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

#[allow(clippy::too_many_lines)]
async fn save_config_sources(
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

/// Reads `api-proxy.yml` for a config response.
///
/// `permissions: None` means the caller is unauthenticated because the Web UI has no
/// auth configured; there is no identity to filter for, so the document is returned in
/// full. This matches `get_config_common` for `config.yml`, which already ships the very
/// same servers and users to the same caller. Filtering with an empty permission set
/// would strip every server and user and leave the Web UI with a config it cannot save
/// back.
async fn get_config_api_proxy_config_common(
    app_state: &Arc<AppState>,
    permissions: Option<PermissionSet>,
) -> axum::response::Response {
    let paths = app_state.app_config.paths.load();
    let api_proxy_file_path = paths.api_proxy_file_path.clone();
    let revision = match read_file_revision(&api_proxy_file_path).await {
        Ok(revision) => revision,
        Err(err) => {
            error!("Failed to read revision for api-proxy.yml '{api_proxy_file_path}': {err}");
            return internal_server_error!();
        }
    };
    // Duplicate-tolerant on purpose: the UI must load the users that
    // carry a pre-existing duplicate so an admin can repair them.
    // Saves stay strict through the candidate validation.
    match read_api_proxy_file_with_templates_allowing_duplicate_subsonic_passwords(
        api_proxy_file_path.as_str(),
        true,
        app_state.app_config.api_proxy.load().as_ref().and_then(|config| config.templates.as_deref()),
    ) {
        Ok(Some(mut api_proxy_dto)) => {
            if let Some(permissions) = permissions {
                filter_api_proxy_by_permissions(&mut api_proxy_dto, permissions);
            }
            let response = axum::response::Json(api_proxy_dto).into_response();
            response_with_revision_header(response, HEADER_CONFIG_API_PROXY_REVISION, &revision)
        }
        Ok(None) => {
            error!("Failed to read api proxy config");
            internal_server_error!()
        }
        Err(err) => {
            error!("Failed to read api proxy config: {err}");
            internal_server_error!()
        }
    }
}

async fn get_config_api_proxy_config_public(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    get_config_api_proxy_config_common(&app_state, None).await
}

async fn save_config_api_proxy_config(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    headers: HeaderMap,
    axum::extract::Json(mut req_api_proxy): axum::extract::Json<ApiProxyConfigDto>,
) -> impl IntoResponse + Send {
    let (api_proxy_file_path, backup_dir) = {
        let paths = app_state.app_config.paths.load();
        let config = app_state.app_config.config.load();
        (paths.api_proxy_file_path.clone(), config.get_backup_dir().to_string())
    };
    let _lock = app_state.app_config.file_locks.write_lock(Path::new(&api_proxy_file_path)).await;

    let current_revision = match read_file_revision(&api_proxy_file_path).await {
        Ok(revision) => revision,
        Err(err) => {
            error!("Failed to read revision for api-proxy.yml '{api_proxy_file_path}': {err}");
            return internal_server_error!();
        }
    };
    if let Some(response) =
        require_matching_revision(&headers, &current_revision, HEADER_CONFIG_API_PROXY_REVISION, "api-proxy.yml")
    {
        return response;
    }

    for server_info in &mut req_api_proxy.server {
        if !server_info.validate() {
            return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Invalid content"})))
                .into_response();
        }
    }

    // TODO if hot reload is on, it is loaded twice, avoid this
    // Build the updated config without mutating global state yet
    let base = app_state.app_config.api_proxy.load().as_deref().cloned().unwrap_or_default();
    let updated_api_proxy = ApiProxyConfig {
        use_user_db: req_api_proxy.use_user_db,
        server: req_api_proxy.server.iter().map(Into::into).collect(),
        auth_error_status: req_api_proxy.auth_error_status,
        credential_generation: req_api_proxy.credential_generation.clone(),
        ..base
    };

    // Full-config validation: catches duplicate server names, duplicate usernames/tokens
    // and users referencing missing servers, which per-row validate() cannot see.
    // The DTO pass tolerates a duplicate the live config already carries;
    // the candidate validation below decides with the repair rule.
    let stored_plans = updated_api_proxy.plans.clone();
    let mut updated_api_proxy_dto = ApiProxyConfigDto::from(&updated_api_proxy);
    if let Err(err) = updated_api_proxy_dto
        .prepare_with_templates_allowing_duplicate_subsonic_passwords(updated_api_proxy.templates.as_deref())
    {
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
    }

    // Plans live in plans.yml, so re-inject them (the DTO round-trip drops them).
    let mut stored_api_proxy =
        ApiProxyConfig::from_dto_with_templates(&updated_api_proxy_dto, updated_api_proxy.templates.clone());
    stored_api_proxy.set_plans(stored_plans);

    // Validate before persistence: a rejected candidate leaves the
    // file and the live config untouched.
    if let Err(err) = app_state.app_config.validate_api_proxy_candidate(&stored_api_proxy) {
        return (axum::http::StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
    }

    if let Some(err) = intern_save_config_api_proxy(&backup_dir, &updated_api_proxy_dto, &api_proxy_file_path).await {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
            .into_response();
    }
    // Persist succeeded — now update in‑memory state with the prepared config.
    if let Err(err) = app_state.app_config.set_api_proxy(stored_api_proxy) {
        return (axum::http::StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()})))
            .into_response();
    }
    app_state.subsonic_users.sync_from_config(&app_state.app_config);
    crate::api::api_utils::sync_tp_bindings_with_config(&app_state).await;

    let updated_revision = match read_file_revision(&api_proxy_file_path).await {
        Ok(revision) => revision,
        Err(err) => {
            error!("Failed to read updated revision for api-proxy.yml '{api_proxy_file_path}': {err}");
            return internal_server_error!();
        }
    };
    response_with_revision_header(StatusCode::OK.into_response(), HEADER_CONFIG_API_PROXY_REVISION, &updated_revision)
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

async fn get_config_common(app_state: &Arc<AppState>, permissions: Option<PermissionSet>) -> axum::response::Response {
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

async fn config_unprotected(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    get_config_common(&app_state, None).await
}

async fn config(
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

async fn get_config_api_proxy_config(
    AuthBearer(token): AuthBearer,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let Some(permissions) = decode_permissions(&app_state, &token).await else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    if !has_any_permission(permissions, &[Permission::ConfigRead, Permission::UserRead, Permission::UserWrite]) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }

    get_config_api_proxy_config_common(&app_state, Some(permissions)).await
}

async fn config_batch_content(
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

async fn get_xtream_login_info(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Json(request): axum::extract::Json<XtreamLoginRequest>,
) -> impl IntoResponse + Send {
    if request.url.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "URL is required"}))).into_response();
    }
    if request.username.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Username is required"}))).into_response();
    }
    if request.password.trim().is_empty() {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": "Password is required"}))).into_response();
    }

    let providers = {
        let sources = app_state.app_config.sources.load();
        sources.provider.clone()
    };
    let input_source = match build_xtream_login_input_source(&request, &providers) {
        Ok(input_source) => input_source,
        Err(err) => {
            error!("Failed to prepare xtream login request: {err}");
            return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
        }
    };
    let snapshot = app_state.http_clients.proxy_manager.snapshot();
    let Ok(route) = xtream_login_route(&snapshot, input_source.provider.as_ref()) else {
        return internal_server_error!();
    };
    // Bind the route to the source: a retried attempt that rebuilds the client for a DNS
    // override keeps the proxy the login was routed through.
    let input_source = input_source.with_route(Some(&route));
    match xtream_login(
        &app_state.app_config,
        &route.clients.default,
        &app_state.event_manager,
        &input_source,
        &request.username,
    )
    .await
    {
        Ok(login_info) => axum::Json(login_info.unwrap_or_default()).into_response(),
        Err(err) => {
            error!("Failed to get xtream login info: {err}");
            (StatusCode::BAD_GATEWAY, axum::Json(json!({"error": "Failed to get Xtream login info"}))).into_response()
        }
    }
}

/// Route of a login request. A login has no configured input, so a `provider://` url can only be
/// routed by a provider assignment; every other url takes the global route.
fn xtream_login_route(
    snapshot: &crate::model::ProxySnapshot,
    provider: Option<&Arc<crate::model::ConfigProvider>>,
) -> Result<crate::model::ProxyRoute, TuliproxError> {
    match provider {
        Some(provider) => snapshot.route_for_provider(provider.name.as_ref()),
        None => snapshot.route(crate::model::ProxySelection::Default),
    }
}

fn build_xtream_login_input_source(
    request: &XtreamLoginRequest,
    providers: &[Arc<crate::model::ConfigProvider>],
) -> Result<InputSource, TuliproxError> {
    let url = request.url.trim();
    let provider = if url.starts_with(PROVIDER_SCHEME_PREFIX) {
        let (provider_name, _) = parse_provider_scheme_url_parts(url)?;
        let request_provider = request.providers.as_ref().and_then(|request_providers| {
            request_providers
                .iter()
                .find(|provider| provider.name.as_ref() == provider_name)
                .map(crate::model::ConfigProvider::from)
                .map(Arc::new)
        });
        Some(
            request_provider
                .into_iter()
                .chain(providers.iter().cloned())
                .find(|provider| provider.name.as_ref() == provider_name)
                .ok_or_else(|| {
                    TuliproxError::ConfigInput(format!("Provider config for '{provider_name}' not found"))
                })?,
        )
    } else {
        None
    };

    Ok(InputSource {
        name: "xtream_login".into(),
        url: get_xtream_stream_url_base(url, &request.username, &request.password),
        provider,
        username: Some(request.username.clone()),
        password: Some(request.password.clone()),
        method: InputFetchMethod::GET,
        headers: HashMap::new(),
        route: crate::model::InputRoute::default(),
    })
}

fn get_config_plans_dto(app_state: &Arc<AppState>) -> Result<PlansConfigDto, TuliproxError> {
    let plans_path = {
        let paths = app_state.app_config.paths.load();
        plans_file_path(paths.api_proxy_file_path.as_str())
    };
    let plans_path_str = plans_path.to_string_lossy().to_string();
    match read_plans_file(&plans_path_str, true) {
        Ok(Some(dto)) => Ok(dto),
        Ok(None) => Ok(PlansConfigDto::default()),
        Err(err) => {
            error!("Failed to read plans config: {err}");
            Err(err)
        }
    }
}

async fn get_config_plans(
    AuthBearer(token): AuthBearer,
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let Some(permissions) = decode_permissions(&app_state, &token).await else {
        return axum::http::StatusCode::UNAUTHORIZED.into_response();
    };
    if !has_any_permission(permissions, &[Permission::ConfigRead, Permission::UserRead, Permission::UserWrite]) {
        return axum::http::StatusCode::FORBIDDEN.into_response();
    }
    match get_config_plans_dto(&app_state) {
        Ok(dto) => axum::response::Json(dto).into_response(),
        Err(_) => internal_server_error!(),
    }
}

async fn get_config_plans_unprotected(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    match get_config_plans_dto(&app_state) {
        Ok(dto) => axum::response::Json(dto).into_response(),
        Err(_) => internal_server_error!(),
    }
}

async fn save_config_plans(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::extract::Json(mut req_plans): axum::extract::Json<PlansConfigDto>,
) -> impl IntoResponse + Send {
    if let Err(err) = req_plans.prepare() {
        return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
    }
    let (api_proxy_file_path, plans_path_str, backup_dir) = {
        let paths = app_state.app_config.paths.load();
        let config = app_state.app_config.config.load();
        (
            paths.api_proxy_file_path.clone(),
            plans_file_path(paths.api_proxy_file_path.as_str()).to_string_lossy().to_string(),
            config.get_backup_dir().to_string(),
        )
    };
    // Lock order is api-proxy first, then plans. Holding the api-proxy
    // mutation lock from the candidate build through the publication
    // keeps a concurrent user save or delete from publishing in
    // between and getting overwritten by this save.
    let _api_proxy_lock = app_state.app_config.file_locks.write_lock(Path::new(&api_proxy_file_path)).await;
    let _lock = app_state.app_config.file_locks.write_lock(Path::new(&plans_path_str)).await;
    // Re-resolve users against the new plans without a restart. Build
    // and validate the candidate before the plans file is written, so
    // a rejection leaves persistence and the live config untouched.
    // Plans do not touch music passwords, so a duplicate carried from
    // startup passes the repair rule and cannot fail the save.
    let updated = app_state.app_config.api_proxy.load().as_deref().map(|api_proxy| {
        let mut updated = api_proxy.clone();
        let plans = req_plans.plans.iter().map(|plan| Arc::new(UserPlan::from(plan))).collect();
        updated.set_plans(plans);
        updated
    });
    if let Some(updated) = &updated {
        if let Err(err) = app_state.app_config.validate_api_proxy_candidate(updated) {
            return (StatusCode::BAD_REQUEST, axum::Json(json!({"error": err.to_string()}))).into_response();
        }
    }
    if let Err(err) = save_plans(&plans_path_str, &backup_dir, &req_plans).await {
        return (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()}))).into_response();
    }
    if let Some(updated) = updated {
        if let Err(err) = app_state.app_config.set_api_proxy(updated) {
            return (StatusCode::INTERNAL_SERVER_ERROR, axum::Json(json!({"error": err.to_string()}))).into_response();
        }
    }
    StatusCode::OK.into_response()
}

async fn get_provider_account_info(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
) -> impl IntoResponse + Send {
    let snapshot = app_state.provider_account_info.snapshot();
    let entries: Vec<ProviderAccountInfoDto> = snapshot
        .iter()
        .map(|((input_name, account_name), record)| ProviderAccountInfoDto {
            input_name: input_name.clone(),
            account_name: account_name.clone(),
            status: record.status,
            exp_date: record.exp_date,
            max_connections: record.max_connections,
            active_connections: record.active_connections,
            source: record.source,
            observed_at: record.observed_at,
            last_check_at: record.last_check_at,
            last_check_error: record.last_check_error.clone(),
        })
        .collect();
    let mut response = axum::Json(entries).into_response();
    response.headers_mut().insert(CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    response
}

pub fn v1_api_config_register(router: Router<Arc<AppState>>) -> axum::Router<Arc<AppState>> {
    router
        .route("/config", axum::routing::get(config_unprotected))
        .route("/config/batchContent/{input_id}", axum::routing::get(config_batch_content))
        .route("/config/xtream/login-info", axum::routing::post(get_xtream_login_info))
        .route("/config/provider-account-info", axum::routing::get(get_provider_account_info))
        .route("/config/main", axum::routing::post(save_config_main))
        .route("/config/sources", axum::routing::post(save_config_sources))
        .route(
            "/config/apiproxy",
            axum::routing::get(get_config_api_proxy_config_public).put(save_config_api_proxy_config),
        )
        .route("/config/plans", axum::routing::get(get_config_plans_unprotected).put(save_config_plans))
}
pub fn v1_api_config_register_with_permissions(app_state: &Arc<AppState>) -> Router<Arc<AppState>> {
    let base_read = Router::new()
        .route("/config", axum::routing::get(config))
        .route("/config/apiproxy", axum::routing::get(get_config_api_proxy_config))
        .route("/config/plans", axum::routing::get(get_config_plans));

    // 2. Source Domain (Read & Write)
    let source_read = Router::new()
        .route("/config/batchContent/{input_id}", axum::routing::get(config_batch_content))
        .route("/config/xtream/login-info", axum::routing::post(get_xtream_login_info))
        .route("/config/provider-account-info", axum::routing::get(get_provider_account_info))
        .layer(permission_layer!(app_state, Permission::SourceRead));

    let source_write = Router::new()
        .route("/config/sources", axum::routing::post(save_config_sources))
        .layer(permission_layer!(app_state, Permission::SourceWrite));

    let config_write = Router::new()
        .route("/config/messaging/test", axum::routing::post(test_messaging))
        .route("/config/main", axum::routing::post(save_config_main))
        .route("/config/apiproxy", axum::routing::put(save_config_api_proxy_config))
        .route("/config/plans", axum::routing::put(save_config_plans))
        .layer(permission_layer!(app_state, Permission::ConfigWrite));

    Router::new().merge(base_read).merge(source_read).merge(source_write).merge(config_write)
}

/// Request body for `POST /config/messaging/test`.
#[derive(serde::Deserialize)]
pub struct MessagingTestRequest {
    /// Event id to simulate. Defaults to `system.info`.
    #[serde(default)]
    pub event: Option<String>,
    /// Restrict to one channel by its stable id (`telegram`, `discord`, ...).
    /// Absent means every configured channel.
    #[serde(default)]
    pub channel: Option<String>,
    /// Render only, send nothing. Lets a template be iterated without
    /// spamming a channel.
    #[serde(default)]
    pub preview: bool,
}

/// What one channel did with the test event.
#[derive(serde::Serialize)]
pub struct MessagingTestChannelResult {
    pub channel: String,
    /// `delivered`, `skipped`, `retry`, `permanent`, or `preview`.
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// Exactly what the channel was asked to send.
    pub rendered: String,
    /// Whether an operator template produced `rendered`.
    pub templated: bool,
}

#[derive(serde::Serialize)]
pub struct MessagingTestResponse {
    pub event: String,
    pub severity: String,
    pub results: Vec<MessagingTestChannelResult>,
}

/// Send (or render) a test notification.
///
/// Messaging config previously had no feedback loop shorter than "save it
/// and wait for something to break". `preview` renders without sending, so a
/// template can be iterated safely.
async fn test_messaging(
    axum::extract::State(app_state): axum::extract::State<Arc<AppState>>,
    axum::Json(request): axum::Json<MessagingTestRequest>,
) -> impl axum::response::IntoResponse {
    let requested = request.event.as_deref().unwrap_or("system.info");
    let Some(event_id) = shared::model::notification::EventId::from_wire(requested) else {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            axum::Json(serde_json::json!({
                "error": format!("unknown event `{requested}`"),
            })),
        )
            .into_response();
    };

    let event = tuliprox_messaging::test_event(event_id);
    let client = app_state.http_clients.default.load();
    let results = tuliprox_messaging::render_and_send_test(
        &app_state.app_config,
        &client,
        &event,
        request.channel.as_deref(),
        request.preview,
    )
    .await;

    let response = MessagingTestResponse {
        event: event.id.to_string(),
        severity: event.severity.to_string(),
        results: results
            .into_iter()
            .map(|outcome| MessagingTestChannelResult {
                channel: outcome.channel,
                outcome: outcome.outcome,
                reason: outcome.reason,
                rendered: outcome.rendered,
                templated: outcome.templated,
            })
            .collect(),
    };
    (axum::http::StatusCode::OK, axum::Json(response)).into_response()
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "plugins")]
    mod plugin_input_secrets {
        use super::super::{mask_sources_plugin_config, merge_sources_plugin_config};
        use shared::model::{ConfigInputDto, SourcesConfigDto, REDACTED_SECRET};

        fn sources(entries: &[(&str, &str, &str)]) -> SourcesConfigDto {
            SourcesConfigDto {
                inputs: entries
                    .iter()
                    .map(|(name, plugin, token)| ConfigInputDto {
                        name: (*name).into(),
                        plugin: Some((*plugin).into()),
                        plugin_config: serde_json::json!({ "api_token": token, "library": "movies" })
                            .as_object()
                            .cloned()
                            .unwrap_or_default(),
                        ..ConfigInputDto::default()
                    })
                    .collect(),
                ..SourcesConfigDto::default()
            }
        }

        #[allow(clippy::unnecessary_wraps)]
        fn paths(plugin: &str) -> Option<Vec<String>> {
            if plugin == "media" {
                Some(vec!["api_token".to_string()])
            } else {
                Some(Vec::new())
            }
        }

        #[test]
        fn a_read_masks_the_secret_and_a_save_of_the_mask_keeps_the_stored_value() {
            let written = sources(&[("living-room", "media", "t-0k3n"), ("env", "media", "${env:TOKEN}")]);
            let mut read = sources(&[("living-room", "media", "resolved"), ("env", "media", "resolved")]);
            mask_sources_plugin_config(&mut read, &written, paths);
            assert_eq!(read.inputs[0].plugin_config["api_token"], REDACTED_SECRET);
            assert_eq!(read.inputs[0].plugin_config["library"], "movies");
            assert_eq!(read.inputs[1].plugin_config["api_token"], "${env:TOKEN}", "a reference stays visible");

            merge_sources_plugin_config(&mut read, &written, paths).expect("merge succeeds");
            assert_eq!(read.inputs[0].plugin_config["api_token"], "t-0k3n");
            assert_eq!(read.inputs[1].plugin_config["api_token"], "${env:TOKEN}");
        }

        #[test]
        fn a_mask_never_takes_the_secret_of_another_plugins_input() {
            let stored = sources(&[("living-room", "other", "t-0k3n")]);
            let mut incoming = sources(&[("living-room", "media", REDACTED_SECRET)]);
            assert!(merge_sources_plugin_config(&mut incoming, &stored, paths).is_err());
            assert_ne!(incoming.inputs[0].plugin_config.get("api_token").and_then(|v| v.as_str()), Some("t-0k3n"));
        }

        #[test]
        fn mask_sources_plugin_config_fails_closed_when_metadata_unavailable_and_merge_restores() {
            let written = sources(&[("living-room", "media", "t-0k3n"), ("env", "media", "${env:TOKEN}")]);
            let mut read = sources(&[("living-room", "media", "resolved"), ("env", "media", "resolved")]);
            // Metadata unavailable (returns None)
            mask_sources_plugin_config(&mut read, &written, |_| None);
            assert_eq!(read.inputs[0].plugin_config["api_token"], REDACTED_SECRET);
            assert_eq!(read.inputs[0].plugin_config["library"], REDACTED_SECRET);
            assert_eq!(read.inputs[1].plugin_config["api_token"], "${env:TOKEN}", "env reference stays");

            // Merge restores the redacted values from stored
            merge_sources_plugin_config(&mut read, &written, |_| None).expect("stored input restores values");
            assert_eq!(read.inputs[0].plugin_config["api_token"], "t-0k3n");
            assert_eq!(read.inputs[0].plugin_config["library"], "movies");
            assert_eq!(read.inputs[1].plugin_config["api_token"], "${env:TOKEN}");
        }

        #[test]
        fn merge_sources_plugin_config_rejects_redacted_secret_when_no_stored_input_exists() {
            let stored = SourcesConfigDto::default();
            let mut incoming = sources(&[("new-input", "media", REDACTED_SECRET)]);
            let err = merge_sources_plugin_config(&mut incoming, &stored, paths)
                .expect_err("should reject save when no stored input exists to restore redacted secret");
            assert!(err.contains("re-enter the secret"), "error should ask to re-enter secret: {err}");
        }
    }

    use super::{
        build_xtream_login_input_source, filter_api_proxy_by_permissions, filter_app_config_by_permissions,
        require_matching_revision, restore_signing_secrets, restore_subsonic_secrets_from_written,
        restore_written_scrobbling, xtream_login_route,
    };
    use crate::model::ConfigProvider;
    use axum::{
        http::{HeaderMap, HeaderValue, StatusCode},
        response::IntoResponse,
    };
    use shared::{
        model::{
            ApiProxyConfigDto, ApiProxyServerInfoDto, AppConfigDto, ConfigDto, ConfigProviderDto, Permission,
            PermissionSet, SourcesConfigDto, TargetUserDto, TemplateDefinitionDto, XtreamLoginRequest,
        },
        utils::{HEADER_CONFIG_SOURCES_REVISION, HEADER_IF_MATCH},
    };
    use std::sync::Arc;

    #[test]
    fn config_page_save_keeps_the_written_plugin_lists() {
        use shared::model::{PluginEntryDto, PluginRepositoryDto, PluginsConfigDto};
        let repository = |url: &str| PluginRepositoryDto {
            id: "community".to_string(),
            name: "Community".to_string(),
            url: url.to_string(),
            enabled: true,
        };
        let written = ConfigDto {
            plugins: Some(PluginsConfigDto {
                repositories: vec![repository("${env:TP_MARKET_URL}")],
                plugins: vec![PluginEntryDto::new("demo-plugin")],
                ..PluginsConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        // The page copy: resolved url, no entries, and a core field the page did edit.
        let mut incoming = ConfigDto {
            plugins: Some(PluginsConfigDto {
                enabled: true,
                repositories: vec![repository("https://resolved.test/m.json")],
                ..PluginsConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        super::restore_written_plugin_lists(&mut incoming, &written);
        let plugins = incoming.plugins.unwrap();
        assert!(plugins.enabled);
        assert_eq!(plugins.repositories, vec![repository("${env:TP_MARKET_URL}")]);
        assert_eq!(plugins.plugins.len(), 1);

        let mut without_block = ConfigDto::default();
        super::restore_written_plugin_lists(&mut without_block, &written);
        assert_eq!(without_block.plugins.unwrap().repositories.len(), 1);

        let mut untouched = ConfigDto::default();
        super::restore_written_plugin_lists(&mut untouched, &ConfigDto::default());
        assert!(untouched.plugins.is_none());
    }

    #[tokio::test]
    async fn origin_target_duration_config_saves_reloads_and_rejects_invalid_values() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use shared::model::{HlsCacheConfigDto, ReverseProxyConfigDto, Secs};
        use tower::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config.yml");
        let hls_cache = HlsCacheConfigDto {
            cache_path: Some(temp.path().join("hls-cache").to_string_lossy().into_owned()),
            ..HlsCacheConfigDto::default()
        };
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            reverse_proxy: Some(crate::model::ReverseProxyConfig::from(&ReverseProxyConfigDto {
                hls_cache: Some(hls_cache.clone()),
                rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
                ..Default::default()
            })),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));
        let mut dto = ConfigDto::default();
        dto.api.host = "127.0.0.1".to_string();
        dto.api.port = 18941;
        dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
        dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
        dto.reverse_proxy = Some(ReverseProxyConfigDto {
            hls_cache: Some(hls_cache),
            rewrite_secret: "00112233445566778899aabbccddeeff".to_string(),
            ..Default::default()
        });
        tokio::fs::write(&file, serde_saphyr::to_string(&dto).unwrap()).await.unwrap();
        assert_eq!(app.hls.proxy.min_origin_target_duration_secs(), Secs::new(0));
        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(&app));
        for value in [6, 0, -1] {
            let revision = super::read_file_revision(file.to_str().unwrap()).await.unwrap();
            let before = tokio::fs::read(&file).await.unwrap();
            let mut body = serde_json::to_value(&dto).unwrap();
            body["reverse_proxy"]["hls_cache"]["min_origin_target_duration_secs"] = serde_json::json!(value);
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/config/main")
                        .header("content-type", "application/json")
                        .header(HEADER_IF_MATCH, revision)
                        .body(Body::from(serde_json::to_vec(&body).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            if value >= 0 {
                let expected = Secs::new(u64::try_from(value).unwrap());
                assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
                let stored: ConfigDto =
                    serde_saphyr::from_str(&tokio::fs::read_to_string(&file).await.unwrap()).unwrap();
                assert_eq!(stored.reverse_proxy.unwrap().hls_cache.unwrap().min_origin_target_duration_secs, expected);
                assert_eq!(
                    app.hls.proxy.min_origin_target_duration_secs(),
                    expected,
                    "save applies preference without restart or general hot reload"
                );
                assert_eq!(
                    app.app_config
                        .config
                        .load()
                        .reverse_proxy
                        .as_ref()
                        .unwrap()
                        .hls_cache
                        .as_ref()
                        .unwrap()
                        .min_origin_target_duration_secs,
                    expected
                );
                super::ConfigFile::Config.reload(&file, &app).await.unwrap();
                assert_eq!(app.hls.proxy.min_origin_target_duration_secs(), expected);
            } else {
                assert!(status.is_client_error(), "{status}");
                assert!(String::from_utf8_lossy(&bytes).contains("min_origin_target_duration_secs"));
                assert_eq!(tokio::fs::read(&file).await.unwrap(), before);
                assert_eq!(app.hls.proxy.min_origin_target_duration_secs(), Secs::new(0));
            }
        }
        assert_origin_timeout_config_contract(&app, &file, &dto, &router).await;
    }

    #[tokio::test]
    async fn save_config_main_rejects_an_invalid_subsonic_block_before_writing() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config.yml");
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));
        let mut dto = ConfigDto::default();
        dto.api.host = "127.0.0.1".to_string();
        dto.api.port = 18942;
        dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
        dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
        tokio::fs::write(&file, serde_saphyr::to_string(&dto).unwrap()).await.unwrap();
        let before = tokio::fs::read(&file).await.unwrap();
        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(&app));

        let mut body = serde_json::to_value(&dto).unwrap();
        body["subsonic"] = serde_json::json!({ "enabled": true, "max_transcodes": 0 });
        let revision = super::read_file_revision(file.to_str().unwrap()).await.unwrap();
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "a zero transcode cap must answer 400");
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("max_transcodes"), "{}", String::from_utf8_lossy(&bytes));
        assert_eq!(tokio::fs::read(&file).await.unwrap(), before, "the invalid config must not be written");
    }

    #[tokio::test]
    async fn save_config_main_rejects_web_player_zero_max_streams_and_drops_empty_section() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config.yml");
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));
        let mut dto = ConfigDto::default();
        dto.api.host = "127.0.0.1".to_string();
        dto.api.port = 18943;
        dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
        dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
        tokio::fs::write(&file, serde_saphyr::to_string(&dto).unwrap()).await.unwrap();
        let before = tokio::fs::read(&file).await.unwrap();
        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(&app));

        let mut body = serde_json::to_value(&dto).unwrap();
        body["web_player"] = serde_json::json!({ "max_streams": 0, "max_conversions": 2 });
        let revision = super::read_file_revision(file.to_str().unwrap()).await.unwrap();
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "max_streams 0 must answer 400");
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert!(String::from_utf8_lossy(&bytes).contains("max_streams"), "{}", String::from_utf8_lossy(&bytes));
        assert_eq!(tokio::fs::read(&file).await.unwrap(), before, "invalid config must not be written");

        let mut default_body = serde_json::to_value(&dto).unwrap();
        default_body["web_player"] = serde_json::json!({ "max_streams": 10, "max_conversions": 2 });
        let revision = super::read_file_revision(file.to_str().unwrap()).await.unwrap();
        let ok_response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&default_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(ok_response.status(), StatusCode::OK);
        let written = tokio::fs::read_to_string(&file).await.unwrap();
        assert!(!written.contains("web_player"), "default web_player section must not be written: {written}");
    }

    #[tokio::test]
    async fn save_config_main_rejects_renaming_a_selected_library_directory() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use shared::model::{InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto};
        use tower::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let file = temp.path().join("config.yml");
        let directory = |name: &str| LibraryScanDirectoryDto {
            path: media.to_string_lossy().into_owned(),
            name: name.to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("music")],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let music_input = Arc::new(crate::model::ConfigInput {
            name: Arc::from("musicin"),
            input_type: InputType::MusicLibrary,
            directories: vec![Arc::from("music")],
            radio: None,
            ..crate::model::ConfigInput::default()
        });
        app.app_config
            .set_sources(crate::model::SourcesConfig { inputs: vec![music_input], ..Default::default() })
            .expect("live input selects the live directory name");
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        let dto = |name: &str| {
            let mut dto = ConfigDto::default();
            dto.api.host = "127.0.0.1".to_string();
            dto.api.port = 18943;
            dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
            dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
            dto.library = Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![directory(name)],
                ..LibraryConfigDto::default()
            });
            dto
        };
        tokio::fs::write(&file, serde_saphyr::to_string(&dto("jazz")).unwrap()).await.unwrap();
        let before = tokio::fs::read(&file).await.unwrap();
        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(&app));
        let post = |body: serde_json::Value| {
            let router = router.clone();
            let file = file.clone();
            async move {
                let revision = super::read_file_revision(file.to_str().unwrap()).await.unwrap();
                router
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/config/main")
                            .header("content-type", "application/json")
                            .header(HEADER_IF_MATCH, revision)
                            .body(Body::from(serde_json::to_vec(&body).unwrap()))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            }
        };

        // Renaming the directory the input selects must be rejected
        // before anything is written: the next config load would fail.
        let response = post(serde_json::to_value(dto("jazz")).unwrap()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("Input 'musicin'"), "{text}");
        assert!(text.contains("unknown library directory 'music'"), "{text}");
        assert_eq!(tokio::fs::read(&file).await.unwrap(), before, "a rejected rename writes nothing");

        // Keeping the selected name saves fine.
        let response = post(serde_json::to_value(dto("music")).unwrap()).await;
        assert_eq!(response.status(), StatusCode::OK);
        let stored = tokio::fs::read_to_string(&file).await.unwrap();
        assert!(stored.contains("music"), "{stored}");
    }

    #[tokio::test]
    async fn save_config_main_checks_the_persisted_sources_not_the_live_snapshot() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use shared::model::{
            ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
        };
        use tower::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let file = temp.path().join("config.yml");
        let sources_file = temp.path().join("source.yml");
        let directory = |name: &str| LibraryScanDirectoryDto {
            path: media.to_string_lossy().into_owned(),
            name: name.to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("music")],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        // The live snapshot selects no directory, but the persisted
        // sources file does. A main save that renames the directory
        // must be judged against the file on disk, or the next load
        // of the pair fails.
        assert!(app.app_config.sources.load().inputs.is_empty());
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = file.to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));
        let persisted_sources = SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                name: Arc::from("musicin"),
                input_type: InputType::MusicLibrary,
                directories: vec!["music".to_string()],
                radio: None,
                ..ConfigInputDto::default()
            }],
            ..SourcesConfigDto::default()
        };
        tokio::fs::write(&sources_file, serde_saphyr::to_string(&persisted_sources).unwrap()).await.unwrap();

        let dto = |name: &str| {
            let mut dto = ConfigDto::default();
            dto.api.host = "127.0.0.1".to_string();
            dto.api.port = 18944;
            dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
            dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
            dto.library = Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![directory(name)],
                ..LibraryConfigDto::default()
            });
            dto
        };
        tokio::fs::write(&file, serde_saphyr::to_string(&dto("music")).unwrap()).await.unwrap();
        let before = tokio::fs::read(&file).await.unwrap();
        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(&app));
        let post = |body: serde_json::Value| {
            let router = router.clone();
            let file = file.clone();
            async move {
                let revision = super::read_file_revision(file.to_str().unwrap()).await.unwrap();
                router
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/config/main")
                            .header("content-type", "application/json")
                            .header(HEADER_IF_MATCH, revision)
                            .body(Body::from(serde_json::to_vec(&body).unwrap()))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            }
        };

        let response = post(serde_json::to_value(dto("jazz")).unwrap()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "renaming a persisted-selected directory is rejected");
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("Input 'musicin'"), "{text}");
        assert_eq!(tokio::fs::read(&file).await.unwrap(), before, "a rejected rename writes nothing");

        let response = post(serde_json::to_value(dto("music")).unwrap()).await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn save_config_main_ignores_external_template_use_in_persisted_sources() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use shared::model::{LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto};
        use tower::ServiceExt;

        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let file = temp.path().join("config.yml");
        let sources_file = temp.path().join("source.yml");
        let template_file = temp.path().join("template.yml");
        let directory = |name: &str| LibraryScanDirectoryDto {
            path: media.to_string_lossy().into_owned(),
            name: name.to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("music")],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = file.to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        paths.template_file_path = Some(template_file.to_string_lossy().into_owned());
        app.app_config.paths.store(Arc::new(paths));

        // The persisted target filter uses a template that only the
        // external template file defines. Preparing the persisted
        // sources without that file rejects it, but the main save only
        // needs the inputs and their directory selections.
        tokio::fs::write(&template_file, "templates:\n  - name: EXTONLY\n    value: 'Name ~ \"x\"'\n").await.unwrap();
        tokio::fs::write(
            &sources_file,
            "inputs:\n  - name: musicin\n    type: music_library\n    directories: [music]\nsources:\n  - inputs: [musicin]\n    targets:\n      - name: music-target\n        filter: \"!EXTONLY!\"\n        output:\n          - type: m3u\n",
        )
        .await
        .unwrap();

        let dto = |name: &str| {
            let mut dto = ConfigDto::default();
            dto.api.host = "127.0.0.1".to_string();
            dto.api.port = 18944;
            dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
            dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
            dto.library = Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![directory(name)],
                ..LibraryConfigDto::default()
            });
            dto
        };
        tokio::fs::write(&file, serde_saphyr::to_string(&dto("music")).unwrap()).await.unwrap();
        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(&app));
        let post = |body: serde_json::Value| {
            let router = router.clone();
            let file = file.clone();
            async move {
                let revision = super::read_file_revision(file.to_str().unwrap()).await.unwrap();
                router
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/config/main")
                            .header("content-type", "application/json")
                            .header(HEADER_IF_MATCH, revision)
                            .body(Body::from(serde_json::to_vec(&body).unwrap()))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            }
        };

        let response = post(serde_json::to_value(dto("music")).unwrap()).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "a main save is not rejected by template use in the persisted sources"
        );

        // The directory check still runs on the parsed inputs:
        // renaming the selected directory stays rejected.
        let response = post(serde_json::to_value(dto("jazz")).unwrap()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "renaming the selected directory is rejected");
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("unknown library directory 'music'"), "{text}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn persisted_counterparts_reject_when_the_parent_dir_is_untraversable() {
        use shared::model::{LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto};
        use std::os::unix::fs::PermissionsExt;

        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let sealed = temp.path().join("sealed");
        tokio::fs::create_dir_all(&sealed).await.unwrap();
        tokio::fs::write(sealed.join("source.yml"), "inputs: []\nsources: []\n").await.unwrap();
        let directory = LibraryScanDirectoryDto {
            path: media.to_string_lossy().into_owned(),
            name: "live".to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        let persisted_dto = ConfigDto {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![directory.clone()],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        tokio::fs::write(sealed.join("config.yml"), serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = sealed.join("config.yml").to_string_lossy().into_owned();
        paths.sources_file_path = sealed.join("source.yml").to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).expect("seal the parent dir");
        if std::fs::read(sealed.join("source.yml")).is_ok() {
            // Permitted to read anyway (for example as root): nothing to prove.
            std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o700)).expect("restore access");
            return;
        }

        let err = super::persisted_source_inputs(&app)
            .await
            .expect_err("an untraversable sources parent rejects instead of using the live snapshot");
        assert!(err.to_string().contains("Failed to read"), "{err}");
        let err = super::persisted_library_scan_directories(&app)
            .await
            .expect_err("an untraversable config parent rejects instead of using the live snapshot");
        assert!(err.to_string().contains("Failed to read"), "{err}");

        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o700)).expect("restore access");

        // A confirmed missing counterpart still falls back to the
        // live snapshot in both directions.
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.config_file_path = temp.path().join("missing-config.yml").to_string_lossy().into_owned();
        paths.sources_file_path = temp.path().join("missing-source.yml").to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));
        let inputs = super::persisted_source_inputs(&app).await.expect("a missing sources file falls back");
        assert_eq!(inputs.len(), 0, "the live snapshot has no inputs in this fixture");
        let dirs = super::persisted_library_scan_directories(&app).await.expect("a missing config file falls back");
        let names: Vec<&str> = dirs.iter().map(|dir| dir.name.as_str()).collect();
        assert_eq!(names, vec!["live"], "the fallback returns the live scan directories");
    }

    #[tokio::test]
    async fn persisted_library_scan_directories_prepares_relative_roots_against_storage_dir() {
        use shared::model::{ConfigDto, LibraryConfigDto, LibraryScanDirectoryDto};

        let temp = tempfile::tempdir().unwrap();
        let storage = temp.path().join("storage");
        let media = storage.join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let expected = std::fs::canonicalize(&media).unwrap().to_string_lossy().into_owned();

        let persisted_dto = ConfigDto {
            storage_dir: Some(storage.to_string_lossy().into_owned()),
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![LibraryScanDirectoryDto {
                    path: "media".to_string(),
                    name: "music".to_string(),
                    ..LibraryScanDirectoryDto::default()
                }],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        let config_file = temp.path().join("config.yml");
        tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

        let config = crate::model::Config {
            storage_dir: storage.to_string_lossy().into_owned(),
            library: Some(crate::model::LibraryConfig::from(&LibraryConfigDto {
                enabled: true,
                scan_directories: vec![LibraryScanDirectoryDto {
                    path: expected.clone(),
                    name: "music".to_string(),
                    ..LibraryScanDirectoryDto::default()
                }],
                ..LibraryConfigDto::default()
            })),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        let dirs = super::persisted_library_scan_directories(&app).await.expect("persisted dirs load");
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].path, expected, "a relative persisted root resolves under the persisted storage dir");
        assert_eq!(dirs[0].name, "music");
    }

    #[tokio::test]
    async fn persisted_library_scan_directories_resolves_against_persisted_storage_dir() {
        use shared::model::{ConfigDto, LibraryConfigDto, LibraryScanDirectoryDto};

        let temp = tempfile::tempdir().unwrap();
        let new_storage = temp.path().join("new-storage");
        let media = new_storage.join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let expected = std::fs::canonicalize(&media).unwrap().to_string_lossy().into_owned();

        let persisted_dto = ConfigDto {
            storage_dir: Some(new_storage.to_string_lossy().into_owned()),
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![LibraryScanDirectoryDto {
                    path: "media".to_string(),
                    name: "music".to_string(),
                    ..LibraryScanDirectoryDto::default()
                }],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        let config_file = temp.path().join("config.yml");
        tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

        // The live storage dir still points at the old location,
        // where no media directory exists.
        let config = crate::model::Config {
            storage_dir: temp.path().join("old-storage").to_string_lossy().into_owned(),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        let dirs = super::persisted_library_scan_directories(&app).await.expect("persisted dirs load");
        assert_eq!(dirs.len(), 1);
        assert_eq!(dirs[0].path, expected, "a relative persisted root resolves under the persisted storage dir");
        assert_eq!(dirs[0].name, "music");
    }

    #[tokio::test]
    async fn save_config_sources_checks_the_persisted_config_not_the_live_snapshot() {
        use axum::response::IntoResponse;
        use shared::model::{
            ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
        };

        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let config_file = temp.path().join("config.yml");
        let sources_file = temp.path().join("source.yml");
        let directory = |name: &str| LibraryScanDirectoryDto {
            path: media.to_string_lossy().into_owned(),
            name: name.to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("music"), directory("jazz")],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        // The persisted config knows only the jazz directory, while
        // the live snapshot still knows music too (hot reload off).
        let persisted_dto = ConfigDto {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![directory("jazz")],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

        let initial_sources = SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                name: Arc::from("input1"),
                input_type: InputType::Library,
                ..ConfigInputDto::default()
            }],
            sources: vec![shared::model::ConfigSourceDto {
                inputs: vec![Arc::from("input1")],
                targets: vec![shared::model::ConfigTargetDto {
                    id: 1,
                    name: "target_1".to_string(),
                    output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto::default())],
                    ..Default::default()
                }],
            }],
            ..SourcesConfigDto::default()
        };
        tokio::fs::write(&sources_file, serde_saphyr::to_string(&initial_sources).unwrap()).await.unwrap();
        super::ConfigFile::load_sources(&app).await.unwrap();
        let before = tokio::fs::read(&sources_file).await.unwrap();

        let mut updated_sources = initial_sources;
        updated_sources.inputs[0].directories = vec!["music".to_string()];
        let rev = super::read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(HEADER_IF_MATCH, HeaderValue::from_str(&rev).unwrap());
        let response =
            super::save_config_sources(axum::extract::State(Arc::clone(&app)), headers, axum::Json(updated_sources))
                .await;
        assert_eq!(
            response.into_response().status(),
            StatusCode::BAD_REQUEST,
            "selecting a directory the persisted config does not have is rejected"
        );
        assert_eq!(tokio::fs::read(&sources_file).await.unwrap(), before, "a rejected sources save writes nothing");
    }

    #[tokio::test]
    async fn save_config_sources_rebuilds_the_music_index_when_the_sync_changes_roots() {
        use axum::response::IntoResponse;
        use shared::model::{
            ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
        };

        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let config_file = temp.path().join("config.yml");
        let sources_file = temp.path().join("source.yml");
        let directory = |name: &str| LibraryScanDirectoryDto {
            path: media.to_string_lossy().into_owned(),
            name: name.to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("music"), directory("jazz")],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        // The persisted config knows only the jazz directory (hot reload off).
        let persisted_dto = ConfigDto {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![directory("jazz")],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

        let initial_sources = SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                name: Arc::from("input1"),
                input_type: InputType::Library,
                ..ConfigInputDto::default()
            }],
            sources: vec![shared::model::ConfigSourceDto {
                inputs: vec![Arc::from("input1")],
                targets: vec![shared::model::ConfigTargetDto {
                    id: 1,
                    name: "target_1".to_string(),
                    output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto::default())],
                    ..Default::default()
                }],
            }],
            ..SourcesConfigDto::default()
        };
        tokio::fs::write(&sources_file, serde_saphyr::to_string(&initial_sources).unwrap()).await.unwrap();
        super::ConfigFile::load_sources(&app).await.unwrap();

        let built_before = app.music_index.built_at_ms();
        let mut updated_sources = initial_sources;
        updated_sources.inputs[0].directories = vec!["jazz".to_string()];
        let rev = super::read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(HEADER_IF_MATCH, HeaderValue::from_str(&rev).unwrap());
        let response =
            super::save_config_sources(axum::extract::State(Arc::clone(&app)), headers, axum::Json(updated_sources))
                .await;
        assert_eq!(response.into_response().status(), StatusCode::OK, "selecting the persisted directory passes");

        let live = app.app_config.config.load();
        let live_names: Vec<&str> = live
            .library
            .as_ref()
            .map_or_else(Vec::new, |library| library.scan_directories.iter().map(|dir| dir.name.as_str()).collect());
        assert_eq!(live_names, vec!["jazz"], "the sync publishes only the persisted roots");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if app.music_index.built_at_ms() != built_before {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "the music index rebuild runs after the sync");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn save_config_sources_restores_live_scan_roots_when_the_reload_fails() {
        use axum::response::IntoResponse;
        use shared::model::{
            ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
        };

        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(media.join("music")).await.unwrap();
        tokio::fs::create_dir_all(media.join("jazz")).await.unwrap();
        let config_file = temp.path().join("config.yml");
        let sources_file = temp.path().join("source.yml");
        // Each directory name owns its own path, so a track under
        // jazz is visible only while the jazz root is live.
        let directory = |name: &str| LibraryScanDirectoryDto {
            path: media.join(name).to_string_lossy().into_owned(),
            name: name.to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("music")],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            storage_dir: temp.path().to_string_lossy().into_owned(),
            subsonic: Some(crate::model::SubsonicConfig { enabled: true, ..Default::default() }),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        // One catalog track, reachable only under the jazz root.
        let jazz_track_path = media.join("jazz").join("Artist").join("Album").join("01 - Song.mp3");
        let jazz_track_id = crate::library::track_id(&jazz_track_path.to_string_lossy()).to_string();
        {
            let storage_path = crate::library::resolve_metadata_storage_path(None, temp.path().to_str().unwrap());
            let storage = crate::library::MetadataStorage::new(storage_path);
            storage.initialize().await.unwrap();
            let entry = crate::library::MetadataCacheEntry::new(
                jazz_track_path.to_string_lossy().into_owned(),
                10,
                1,
                crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                    title: "Song".to_string(),
                    artist: "Artist".to_string(),
                    album: "Album".to_string(),
                    ..crate::library::MusicMetadata::default()
                }),
            );
            storage.store(&entry).await.unwrap();
        }

        // The persisted config knows only the jazz directory (hot reload off).
        let persisted_dto = ConfigDto {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![directory("jazz")],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

        let initial_sources = SourcesConfigDto {
            inputs: vec![
                ConfigInputDto {
                    name: Arc::from("musicin"),
                    input_type: InputType::MusicLibrary,
                    ..ConfigInputDto::default()
                },
                ConfigInputDto {
                    name: Arc::from("input1"),
                    input_type: InputType::Library,
                    ..ConfigInputDto::default()
                },
            ],
            sources: vec![shared::model::ConfigSourceDto {
                inputs: vec![Arc::from("musicin"), Arc::from("input1")],
                targets: vec![
                    shared::model::ConfigTargetDto {
                        id: 1,
                        name: "target_1".to_string(),
                        output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto::default())],
                        ..Default::default()
                    },
                    shared::model::ConfigTargetDto {
                        id: 2,
                        name: "musictarget".to_string(),
                        output: vec![shared::model::TargetOutputDto::Subsonic(
                            shared::model::SubsonicTargetOutputDto::default(),
                        )],
                        ..Default::default()
                    },
                ],
            }],
            ..SourcesConfigDto::default()
        };
        tokio::fs::write(&sources_file, serde_saphyr::to_string(&initial_sources).unwrap()).await.unwrap();
        super::ConfigFile::load_sources(&app).await.unwrap();
        let original_sources = tokio::fs::read(&sources_file).await.unwrap();

        // A regular file at the bouquet dir makes the bouquet
        // mutation fail after the reload, when the save removes
        // target_1 (the music target stays, so the index gate is open).
        let bouquet_dir = temp.path().join("bouquets");
        tokio::fs::write(&bouquet_dir, b"blocked").await.unwrap();

        let live_names = |app: &Arc<crate::api::model::AppState>| -> Vec<String> {
            let live = app.app_config.config.load();
            live.library
                .as_ref()
                .map_or_else(Vec::new, |library| library.scan_directories.iter().map(|dir| dir.name.clone()).collect())
        };
        let mut updated_sources = initial_sources;
        updated_sources.inputs[0].directories = vec!["jazz".to_string()];
        updated_sources.sources = vec![shared::model::ConfigSourceDto {
            inputs: vec![Arc::from("musicin")],
            targets: vec![shared::model::ConfigTargetDto {
                id: 2,
                name: "musictarget".to_string(),
                output: vec![shared::model::TargetOutputDto::Subsonic(
                    shared::model::SubsonicTargetOutputDto::default(),
                )],
                ..Default::default()
            }],
        }];
        let save = |app: Arc<crate::api::model::AppState>,
                    sources_file: std::path::PathBuf,
                    payload: SourcesConfigDto| async move {
            let rev = super::read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
            let mut headers = HeaderMap::new();
            headers.insert(HEADER_IF_MATCH, HeaderValue::from_str(&rev).unwrap());
            super::save_config_sources(axum::extract::State(app), headers, axum::Json(payload)).await.into_response()
        };
        let built_before = app.music_index.built_at_ms();
        let response = save(Arc::clone(&app), sources_file.clone(), updated_sources.clone()).await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR, "a failing reload rejects the save");
        assert_eq!(
            tokio::fs::read(&sources_file).await.unwrap(),
            original_sources,
            "the rollback restores the sources file"
        );
        assert_eq!(live_names(&app), vec!["music".to_string()], "the rollback restores the previous live scan roots");

        // The failed reload may publish an index over the jazz root
        // before the rollback build runs over the restored music root,
        // so wait for a new index without the jazz track.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if app.music_index.built_at_ms() != built_before && app.music_index.load().track(&jazz_track_id).is_none() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "the rollback rebuild runs");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let rollback_built_at = app.music_index.built_at_ms();
        assert_ne!(rollback_built_at, built_before, "the rollback build published");
        assert_eq!(app.music_index.load().track_count(), 0, "the rollback index holds no jazz track");
        assert!(
            app.music_index.load().track(&jazz_track_id).is_none(),
            "the jazz track is invisible under the restored roots"
        );

        // With the bouquet dir readable again, the retry syncs the
        // roots anew and must publish an index that actually
        // contains the jazz track, the retry-only root's track.
        tokio::fs::remove_file(&bouquet_dir).await.unwrap();
        tokio::fs::create_dir_all(&bouquet_dir).await.unwrap();
        let response = save(app.clone(), sources_file.clone(), updated_sources).await;
        assert_eq!(response.status(), StatusCode::OK, "the retry succeeds: {response:?}");
        assert_eq!(live_names(&app), vec!["jazz".to_string()], "the retry publishes the persisted roots");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let index = app.music_index.load();
            if app.music_index.built_at_ms() != rollback_built_at && index.track(&jazz_track_id).is_some() {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "the retry rebuild publishes the jazz track");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let index = app.music_index.load();
        assert_eq!(index.track_count(), 1, "the retry index holds exactly the jazz track");
        let track = index.track(&jazz_track_id).expect("the jazz track is visible after the retry");
        assert_eq!(track.title.as_ref(), "Song");
        assert_eq!(track.path.as_ref(), jazz_track_path.to_str().expect("utf8 track path"));
    }

    #[tokio::test]
    async fn config_reload_waits_for_the_sources_save_lock() {
        let temp = tempfile::tempdir().unwrap();
        let config_file = temp.path().join("config.yml");
        let storage_a = temp.path().join("storage-a");
        let storage_b = temp.path().join("storage-b");
        let mut dto = ConfigDto {
            storage_dir: Some(storage_a.to_string_lossy().into_owned()),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };
        tokio::fs::write(&config_file, serde_saphyr::to_string(&dto).unwrap()).await.unwrap();
        let app = crate::api::model::create_test_app_state(crate::model::Config::default());
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        paths.sources_file_path = temp.path().join("source.yml").to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));
        super::ConfigFile::Config.reload(&config_file, &app).await.unwrap();
        assert_eq!(app.app_config.config.load().storage_dir, storage_a.to_string_lossy().into_owned());

        dto.storage_dir = Some(storage_b.to_string_lossy().into_owned());
        tokio::fs::write(&config_file, serde_saphyr::to_string(&dto).unwrap()).await.unwrap();
        let save_lock = app.app_config.file_locks.write_lock_str(super::CONFIG_SOURCES_SAVE_LOCK).await;
        let reload_app = Arc::clone(&app);
        let reload_path = config_file.clone();
        let mut reload = tokio::spawn(async move { super::ConfigFile::Config.reload(&reload_path, &reload_app).await });
        let finished_while_locked = tokio::time::timeout(std::time::Duration::from_secs(2), &mut reload).await.is_ok();
        assert!(!finished_while_locked, "the config reload must wait for the sources save lock");
        assert_eq!(
            app.app_config.config.load().storage_dir,
            storage_a.to_string_lossy().into_owned(),
            "no newer publication lands while the save lock is held"
        );
        drop(save_lock);
        reload.await.unwrap().unwrap();
        assert_eq!(app.app_config.config.load().storage_dir, storage_b.to_string_lossy().into_owned());
        app.cancel_tokens.load().file_watch.cancel();
    }

    #[tokio::test]
    async fn rollback_restores_live_roots_and_rebuilds_when_disk_restore_fails() {
        use shared::model::{LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto};

        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let directory = |name: &str| LibraryScanDirectoryDto {
            path: media.to_string_lossy().into_owned(),
            name: name.to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("jazz")],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            storage_dir: temp.path().to_string_lossy().into_owned(),
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let previous_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("music"), directory("jazz")],
            ..LibraryConfigDto::default()
        });
        let previous = previous_library.scan_directories.clone();

        // A regular file as the parent makes the disk restore fail.
        let blocked_parent = temp.path().join("blocked-file");
        tokio::fs::write(&blocked_parent, b"not a directory").await.unwrap();
        let sources_path = blocked_parent.join("source.yml");

        let built_before = app.music_index.built_at_ms();
        let update_err = shared::error::TuliproxError::Config("save failed".to_string());
        let response = super::roll_back_sources_after_update_failure(
            &app,
            &sources_path,
            Some(b"new source content\n"),
            None,
            Some(previous),
            &update_err,
        )
        .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let live = app.app_config.config.load();
        let live_names: Vec<&str> = live
            .library
            .as_ref()
            .map_or_else(Vec::new, |library| library.scan_directories.iter().map(|dir| dir.name.as_str()).collect());
        assert_eq!(
            live_names,
            vec!["music", "jazz"],
            "the live roots are restored before the failing disk rollback step"
        );
        drop(live);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if app.music_index.built_at_ms() != built_before {
                break;
            }
            assert!(tokio::time::Instant::now() < deadline, "the rollback queues a music index rebuild");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    }

    #[test]
    fn config_filter_redacts_lastfm_secrets_and_keeps_env_references() {
        use shared::model::{
            LastFmConfigDto, ListenBrainzConfigDto, ScrobblingConfigDto, SubsonicConfigDto, REDACTED_SECRET,
        };

        let with_secrets = |api_key: Option<String>, api_secret: Option<String>| AppConfigDto {
            config: ConfigDto {
                subsonic: Some(SubsonicConfigDto {
                    enabled: true,
                    scrobbling: ScrobblingConfigDto {
                        listenbrainz: ListenBrainzConfigDto::default(),
                        lastfm: LastFmConfigDto { enabled: true, api_key, api_secret },
                    },
                    ..SubsonicConfigDto::default()
                }),
                ..ConfigDto::default()
            },
            ..AppConfigDto::default()
        };

        let mut literal = with_secrets(Some("key-123".to_string()), Some("secret-456".to_string()));
        filter_app_config_by_permissions(&mut literal, None, true, false);
        let lastfm = &literal.config.subsonic.as_ref().expect("subsonic block").scrobbling.lastfm;
        assert_eq!(lastfm.api_key.as_deref(), Some(REDACTED_SECRET));
        assert_eq!(lastfm.api_secret.as_deref(), Some(REDACTED_SECRET));

        let mut referenced =
            with_secrets(Some("${env:NC1_LFM_KEY}".to_string()), Some("${env:NC1_LFM_SECRET}".to_string()));
        filter_app_config_by_permissions(&mut referenced, None, true, false);
        let lastfm = &referenced.config.subsonic.as_ref().expect("subsonic block").scrobbling.lastfm;
        assert_eq!(lastfm.api_key.as_deref(), Some("${env:NC1_LFM_KEY}"));
        assert_eq!(lastfm.api_secret.as_deref(), Some("${env:NC1_LFM_SECRET}"));
    }

    #[test]
    fn config_filter_redacts_signing_secret_and_restore_brings_it_back() {
        use shared::{
            model::{ConfigInputDto, ConfigInputOptionsDto, RedirectSigningDto, REDACTED_SECRET},
            utils::Internable,
        };

        fn app_with(secret: &str) -> AppConfigDto {
            let mut app = AppConfigDto::default();
            app.sources.inputs.push(ConfigInputDto {
                name: "signed".intern(),
                options: Some(ConfigInputOptionsDto {
                    redirect_signing: Some(RedirectSigningDto { secret: secret.to_string(), ..Default::default() }),
                    ..ConfigInputOptionsDto::default()
                }),
                ..ConfigInputDto::default()
            });
            app
        }

        let secret_of = |app: &AppConfigDto| {
            app.sources.inputs[0]
                .options
                .as_ref()
                .expect("options")
                .redirect_signing
                .as_ref()
                .expect("signing")
                .secret
                .clone()
        };

        let mut literal = app_with("literal-secret-value");
        filter_app_config_by_permissions(&mut literal, None, false, false);
        assert!(secret_of(&literal).starts_with(REDACTED_SECRET), "{}", secret_of(&literal));
        assert!(!secret_of(&literal).contains("literal-secret-value"));

        let stored = app_with("literal-secret-value");
        let mut plain_mask = app_with(REDACTED_SECRET);
        restore_signing_secrets(&mut plain_mask.sources, &stored.sources).expect("a plain mask goes by the name");
        assert_eq!(secret_of(&plain_mask), "literal-secret-value");

        let mut incoming = literal.sources.clone();
        restore_signing_secrets(&mut incoming, &stored.sources).expect("restore");
        assert_eq!(
            incoming.inputs[0].options.as_ref().expect("options").redirect_signing.as_ref().expect("signing").secret,
            "literal-secret-value"
        );

        let mut referenced = app_with("${env:TULIPROX_SIGNING_SECRET}");
        filter_app_config_by_permissions(&mut referenced, None, false, false);
        assert_eq!(secret_of(&referenced), "${env:TULIPROX_SIGNING_SECRET}");

        let mut orphan = literal.sources.clone();
        let empty = shared::model::SourcesConfigDto::default();
        assert!(restore_signing_secrets(&mut orphan, &empty).is_err(), "a mask without a stored value must fail");
    }

    #[test]
    fn renamed_and_swapped_inputs_keep_their_own_signing_secret() {
        use shared::{
            model::{ConfigInputDto, ConfigInputOptionsDto, RedirectSigningDto},
            utils::Internable,
        };

        let input = |name: &str, secret: &str| ConfigInputDto {
            name: name.intern(),
            options: Some(ConfigInputOptionsDto {
                redirect_signing: Some(RedirectSigningDto { secret: secret.to_string(), ..Default::default() }),
                ..ConfigInputOptionsDto::default()
            }),
            ..ConfigInputDto::default()
        };
        let mut stored = AppConfigDto::default();
        stored.sources.inputs = vec![input("a", "secret-a"), input("b", "secret-b"), input("c", "secret-c")];
        let mut shown = stored.clone();
        filter_app_config_by_permissions(&mut shown, None, false, false);

        let mut incoming = shown.sources;
        incoming.inputs[0].name = "b".intern();
        incoming.inputs[1].name = "a".intern();
        incoming.inputs[2].name = "new".intern();
        restore_signing_secrets(&mut incoming, &stored.sources).expect("every mask has a stored secret");
        let secrets: Vec<(&str, &str)> = incoming
            .inputs
            .iter()
            .map(|input| {
                let signing = input.options.as_ref().and_then(|options| options.redirect_signing.as_ref());
                (input.name.as_ref(), signing.expect("signing").secret.as_str())
            })
            .collect();
        assert_eq!(secrets, vec![("b", "secret-a"), ("a", "secret-b"), ("new", "secret-c")]);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn save_config_main_accepts_lastfm_env_references_and_restores_a_redacted_secret() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use shared::model::{
            LastFmConfigDto, ListenBrainzConfigDto, ScrobblingConfigDto, SubsonicConfigDto, REDACTED_SECRET,
        };
        use tower::ServiceExt;

        std::env::set_var("NC1_LFM_KEY", "env-key-value");
        std::env::set_var("NC1_LFM_SECRET", "env-secret-value");
        std::env::set_var("NC1_LB_URL", "https://lb.example.test");
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("config.yml");
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));
        let subsonic = |api_key: &str, api_secret: &str| SubsonicConfigDto {
            enabled: true,
            scrobbling: ScrobblingConfigDto {
                listenbrainz: ListenBrainzConfigDto { enabled: true, api_url: "${env:NC1_LB_URL}".to_string() },
                lastfm: LastFmConfigDto {
                    enabled: true,
                    api_key: Some(api_key.to_string()),
                    api_secret: Some(api_secret.to_string()),
                },
            },
            ..SubsonicConfigDto::default()
        };
        let dto_with = |subsonic: SubsonicConfigDto| {
            let mut dto = ConfigDto::default();
            dto.api.host = "127.0.0.1".to_string();
            dto.api.port = 18946;
            dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
            dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
            dto.subsonic = Some(subsonic);
            dto
        };
        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(&app));
        let post = |body: serde_json::Value| {
            let router = router.clone();
            let file = file.clone();
            async move {
                let revision = super::read_file_revision(file.to_str().unwrap()).await.unwrap();
                let response = router
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/config/main")
                            .header("content-type", "application/json")
                            .header(HEADER_IF_MATCH, revision)
                            .body(Body::from(serde_json::to_vec(&body).unwrap()))
                            .unwrap(),
                    )
                    .await
                    .unwrap();
                let status = response.status();
                let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
                (status, String::from_utf8_lossy(&bytes).into_owned())
            }
        };

        // The documented env references validate once resolved on a
        // copy and stay unresolved in the written file.
        let referenced = dto_with(subsonic("${env:NC1_LFM_KEY}", "${env:NC1_LFM_SECRET}"));
        tokio::fs::write(&file, serde_saphyr::to_string(&referenced).unwrap()).await.unwrap();
        let (status, text) = post(serde_json::to_value(&referenced).unwrap()).await;
        let saved_referenced = tokio::fs::read_to_string(&file).await.unwrap();

        // A mask echoed back by the page restores the stored literal
        // instead of writing the mask over it.
        let literal = dto_with(subsonic("literal-key", "literal-secret"));
        tokio::fs::write(&file, serde_saphyr::to_string(&literal).unwrap()).await.unwrap();
        let masked = dto_with(subsonic(REDACTED_SECRET, REDACTED_SECRET));
        let (masked_status, masked_text) = post(serde_json::to_value(&masked).unwrap()).await;
        let saved_literal = tokio::fs::read_to_string(&file).await.unwrap();

        std::env::remove_var("NC1_LFM_KEY");
        std::env::remove_var("NC1_LFM_SECRET");
        std::env::remove_var("NC1_LB_URL");

        assert_eq!(status, StatusCode::OK, "env references must validate: {text}");
        assert!(
            saved_referenced.contains("${env:NC1_LFM_SECRET}"),
            "the placeholder stays written: {saved_referenced}"
        );
        assert!(!saved_referenced.contains("env-secret-value"), "the resolved secret stays out: {saved_referenced}");
        assert!(!saved_referenced.contains("env-key-value"), "the resolved key stays out: {saved_referenced}");
        assert_eq!(masked_status, StatusCode::OK, "a redacted echo must save: {masked_text}");
        assert!(saved_literal.contains("literal-secret"), "the stored secret is restored: {saved_literal}");
        assert!(!saved_literal.contains(REDACTED_SECRET), "the mask is never written: {saved_literal}");
    }

    #[test]
    fn artist_image_keys_are_masked_and_restored_like_the_lastfm_key() {
        use shared::model::{ArtistImagesConfigDto, SubsonicConfigDto, REDACTED_SECRET};

        std::env::set_var("NC1_FANART_KEY", "fanart-resolved-value");
        let images = |theaudiodb: &str, fanart: &str| ArtistImagesConfigDto {
            theaudiodb_api_key: Some(theaudiodb.to_string()),
            fanart_api_key: Some(fanart.to_string()),
            cache_days: 30,
        };
        let subsonic = |artist_images: ArtistImagesConfigDto| {
            Some(SubsonicConfigDto { enabled: true, artist_images, ..SubsonicConfigDto::default() })
        };

        // The read filter masks a literal key and keeps an env reference.
        let mut shown_config = AppConfigDto::default();
        shown_config.config.subsonic = subsonic(images("adb-real", "${env:NC1_FANART_KEY}"));
        filter_app_config_by_permissions(&mut shown_config, None, false, false);
        let shown = shown_config.config.subsonic.expect("subsonic block");
        assert_eq!(shown.artist_images.theaudiodb_api_key.as_deref(), Some(REDACTED_SECRET));
        assert_eq!(shown.artist_images.fanart_api_key.as_deref(), Some("${env:NC1_FANART_KEY}"));

        let written =
            ConfigDto { subsonic: subsonic(images("adb-real", "${env:NC1_FANART_KEY}")), ..ConfigDto::default() };

        // A masked echo on save restores the stored literal, and an
        // echoed resolved env value restores the reference.
        let mut incoming =
            ConfigDto { subsonic: subsonic(images(REDACTED_SECRET, "fanart-resolved-value")), ..ConfigDto::default() };
        restore_subsonic_secrets_from_written(&mut incoming, &written);
        let saved = incoming.subsonic.expect("subsonic block");
        assert_eq!(saved.artist_images.theaudiodb_api_key.as_deref(), Some("adb-real"));
        assert_eq!(saved.artist_images.fanart_api_key.as_deref(), Some("${env:NC1_FANART_KEY}"));

        // On read the written env reference wins over the resolved copy.
        let mut read =
            ConfigDto { subsonic: subsonic(images("adb-resolved", "fanart-resolved-value")), ..ConfigDto::default() };
        restore_written_scrobbling(&mut read, &written);
        let read_back = read.subsonic.expect("subsonic block");
        assert_eq!(read_back.artist_images.theaudiodb_api_key.as_deref(), Some("adb-resolved"));
        assert_eq!(read_back.artist_images.fanart_api_key.as_deref(), Some("${env:NC1_FANART_KEY}"));

        std::env::remove_var("NC1_FANART_KEY");
    }

    #[tokio::test]
    async fn save_config_sources_succeeds_when_the_persisted_config_adds_a_directory() {
        use axum::response::IntoResponse;
        use shared::model::{
            ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
        };

        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let config_file = temp.path().join("config.yml");
        let sources_file = temp.path().join("source.yml");
        let directory = |name: &str| LibraryScanDirectoryDto {
            path: media.to_string_lossy().into_owned(),
            name: name.to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        // The live snapshot lags the persisted config (hot reload
        // off): live knows only music, the file also knows jazz.
        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("music")],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        let persisted_dto = ConfigDto {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![directory("music"), directory("jazz")],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

        let initial_sources = SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                name: Arc::from("musicin"),
                input_type: InputType::MusicLibrary,
                ..ConfigInputDto::default()
            }],
            ..SourcesConfigDto::default()
        };
        tokio::fs::write(&sources_file, serde_saphyr::to_string(&initial_sources).unwrap()).await.unwrap();
        super::ConfigFile::load_sources(&app).await.unwrap();

        let mut updated_sources = initial_sources;
        updated_sources.inputs[0].directories = vec!["jazz".to_string()];
        let rev = super::read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(HEADER_IF_MATCH, HeaderValue::from_str(&rev).unwrap());
        let response =
            super::save_config_sources(axum::extract::State(Arc::clone(&app)), headers, axum::Json(updated_sources))
                .await;
        let status = response.into_response().status();
        let saved = tokio::fs::read_to_string(&sources_file).await.unwrap();
        assert_eq!(status, StatusCode::OK, "a directory from the persisted config saves: {saved}");
        assert!(saved.contains("jazz"), "the saved sources keep the new input: {saved}");
        let live_inputs = app.app_config.sources.load();
        assert_eq!(live_inputs.inputs.len(), 1);
        let live_directories: Vec<&str> = live_inputs.inputs[0].directories.iter().map(AsRef::as_ref).collect();
        assert_eq!(live_directories, vec!["jazz"], "the new sources go live instead of rolling back");
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn save_config_main_resolves_env_in_persisted_sources_and_rejects_an_unreadable_one() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use shared::model::{
            ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
        };
        use tower::ServiceExt;

        std::env::set_var("TULIPROX_TEST_CR6_MAIN_DIR", "music");
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let file = temp.path().join("config.yml");
        let sources_file = temp.path().join("source.yml");
        let directory = |name: &str| LibraryScanDirectoryDto {
            path: media.to_string_lossy().into_owned(),
            name: name.to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("music")],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = file.to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));
        // The persisted selection names the directory through an env
        // placeholder; only the env-resolved read can match it.
        let persisted_sources = SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                name: Arc::from("musicin"),
                input_type: InputType::MusicLibrary,
                directories: vec!["${env:TULIPROX_TEST_CR6_MAIN_DIR}".to_string()],
                radio: None,
                ..ConfigInputDto::default()
            }],
            ..SourcesConfigDto::default()
        };
        tokio::fs::write(&sources_file, serde_saphyr::to_string(&persisted_sources).unwrap()).await.unwrap();

        let dto = |name: &str| {
            let mut dto = ConfigDto::default();
            dto.api.host = "127.0.0.1".to_string();
            dto.api.port = 18945;
            dto.storage_dir = Some(temp.path().to_string_lossy().into_owned());
            dto.backup_dir = Some(temp.path().join("backup").to_string_lossy().into_owned());
            dto.library = Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![directory(name)],
                ..LibraryConfigDto::default()
            });
            dto
        };
        tokio::fs::write(&file, serde_saphyr::to_string(&dto("music")).unwrap()).await.unwrap();
        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(&app));
        let post = |body: serde_json::Value| {
            let router = router.clone();
            let file = file.clone();
            async move {
                let revision = super::read_file_revision(file.to_str().unwrap()).await.unwrap();
                router
                    .oneshot(
                        Request::builder()
                            .method("POST")
                            .uri("/config/main")
                            .header("content-type", "application/json")
                            .header(HEADER_IF_MATCH, revision)
                            .body(Body::from(serde_json::to_vec(&body).unwrap()))
                            .unwrap(),
                    )
                    .await
                    .unwrap()
            }
        };

        let response = post(serde_json::to_value(dto("music")).unwrap()).await;
        assert_eq!(response.status(), StatusCode::OK, "the env-resolved selection matches the kept directory name");

        let response = post(serde_json::to_value(dto("jazz")).unwrap()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "renaming the resolved directory is rejected");
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("unknown library directory 'music'"), "{text}");

        // An unreadable counterpart rejects the save instead of
        // falling back to the live snapshot, and writes nothing.
        tokio::fs::write(&sources_file, "inputs: [unclosed\n").await.unwrap();
        let before = tokio::fs::read(&file).await.unwrap();
        let response = post(serde_json::to_value(dto("jazz")).unwrap()).await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "an unreadable sources file rejects the main save");
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("Failed to read"), "{text}");
        assert_eq!(tokio::fs::read(&file).await.unwrap(), before, "a rejected save writes nothing");

        // A confirmed missing counterpart still falls back to the
        // live snapshot (which selects no directory here).
        tokio::fs::remove_file(&sources_file).await.unwrap();
        let response = post(serde_json::to_value(dto("jazz")).unwrap()).await;
        assert_eq!(response.status(), StatusCode::OK, "a missing sources file keeps the live fallback");
        std::env::remove_var("TULIPROX_TEST_CR6_MAIN_DIR");
    }

    #[tokio::test]
    async fn save_config_sources_resolves_env_in_persisted_config_and_rejects_an_unreadable_one() {
        use shared::model::{
            ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
        };

        std::env::set_var("TULIPROX_TEST_CR6_SOURCES_DIR", "jazz");
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let config_file = temp.path().join("config.yml");
        let sources_file = temp.path().join("source.yml");
        let directory = |name: &str| LibraryScanDirectoryDto {
            path: media.to_string_lossy().into_owned(),
            name: name.to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory("music"), directory("jazz")],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        // The persisted directory name rides on an env placeholder.
        let persisted_dto = ConfigDto {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![directory("${env:TULIPROX_TEST_CR6_SOURCES_DIR}")],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

        let sources_with = |selection: &str| SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                name: Arc::from("musicin"),
                input_type: InputType::MusicLibrary,
                directories: vec![selection.to_string()],
                radio: None,
                ..ConfigInputDto::default()
            }],
            ..SourcesConfigDto::default()
        };
        super::validate_sources_against_persisted_config(&app, &sources_with("jazz"))
            .await
            .expect("the env-resolved directory name matches the selection");
        let err = super::validate_sources_against_persisted_config(&app, &sources_with("music"))
            .await
            .expect_err("the persisted config knows only the resolved jazz directory");
        assert!(err.to_string().contains("unknown library directory 'music'"), "{err}");

        tokio::fs::write(&config_file, "library: [unclosed\n").await.unwrap();
        let err = super::validate_sources_against_persisted_config(&app, &sources_with("jazz"))
            .await
            .expect_err("an unreadable config counterpart rejects instead of using the live snapshot");
        assert!(err.to_string().contains("Failed to read"), "{err}");

        tokio::fs::remove_file(&config_file).await.unwrap();
        super::validate_sources_against_persisted_config(&app, &sources_with("jazz"))
            .await
            .expect("a missing config file keeps the live fallback");
        std::env::remove_var("TULIPROX_TEST_CR6_SOURCES_DIR");
        let _ = sources_file;
    }

    #[tokio::test]
    async fn save_config_sources_resolves_env_in_incoming_selection() {
        use shared::model::{
            ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
        };

        std::env::set_var("TULIPROX_TEST_CR9_DIR", "jazz");
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let config_file = temp.path().join("config.yml");
        let directory = LibraryScanDirectoryDto {
            path: media.to_string_lossy().into_owned(),
            name: "jazz".to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory.clone()],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        let persisted_dto = ConfigDto {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![directory],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

        // The incoming selection carries an env placeholder, as a
        // hand-written source.yml can. Validation resolves it in the
        // copy it checks; the saved dto keeps the placeholder.
        let sources = SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                name: Arc::from("musicin"),
                input_type: InputType::MusicLibrary,
                directories: vec![" ${env:TULIPROX_TEST_CR9_DIR} ".to_string()],
                radio: None,
                ..ConfigInputDto::default()
            }],
            ..SourcesConfigDto::default()
        };
        super::validate_sources_against_persisted_config(&app, &sources)
            .await
            .expect("the resolved selection matches the configured directory");
        assert_eq!(sources.inputs[0].directories, vec![" ${env:TULIPROX_TEST_CR9_DIR} ".to_string()]);

        std::env::set_var("TULIPROX_TEST_CR9_DIR", "other");
        let err = super::validate_sources_against_persisted_config(&app, &sources)
            .await
            .expect_err("a selection resolving elsewhere stays rejected");
        assert!(err.to_string().contains("unknown library directory 'other'"), "{err}");
        std::env::remove_var("TULIPROX_TEST_CR9_DIR");
    }

    #[tokio::test]
    async fn validate_library_directories_resolves_env_in_the_incoming_config() {
        use shared::model::{
            ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
        };

        std::env::set_var("TULIPROX_TEST_NC2_NAME", "music");
        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        std::env::set_var("TULIPROX_TEST_NC2_PATH", media.to_string_lossy().into_owned());
        let sources_file = temp.path().join("source.yml");
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));
        let persisted_sources = SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                name: Arc::from("musicin"),
                input_type: InputType::MusicLibrary,
                directories: vec!["music".to_string(), "media".to_string()],
                radio: None,
                ..ConfigInputDto::default()
            }],
            ..SourcesConfigDto::default()
        };
        tokio::fs::write(&sources_file, serde_saphyr::to_string(&persisted_sources).unwrap()).await.unwrap();

        let cfg = ConfigDto {
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![
                    LibraryScanDirectoryDto {
                        path: media.to_string_lossy().into_owned(),
                        name: "${env:TULIPROX_TEST_NC2_NAME}".to_string(),
                        content_type: LibraryContentType::Music,
                        ..LibraryScanDirectoryDto::default()
                    },
                    LibraryScanDirectoryDto {
                        path: "${env:TULIPROX_TEST_NC2_PATH}".to_string(),
                        name: String::new(),
                        content_type: LibraryContentType::Music,
                        ..LibraryScanDirectoryDto::default()
                    },
                ],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        super::validate_library_input_directories(&app, &cfg)
            .await
            .expect("env references in the incoming directories resolve before validation");
        std::env::remove_var("TULIPROX_TEST_NC2_NAME");
        std::env::remove_var("TULIPROX_TEST_NC2_PATH");
    }

    #[tokio::test]
    async fn persisted_sources_directory_selection_is_trimmed_before_validation() {
        use shared::model::{
            ConfigInputDto, InputType, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, SourcesConfigDto,
        };

        let temp = tempfile::tempdir().unwrap();
        let media = temp.path().join("media");
        tokio::fs::create_dir_all(&media).await.unwrap();
        let config_file = temp.path().join("config.yml");
        let sources_file = temp.path().join("source.yml");
        let directory = LibraryScanDirectoryDto {
            path: media.to_string_lossy().into_owned(),
            name: "music".to_string(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        };
        let live_library = crate::model::LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            scan_directories: vec![directory.clone()],
            ..LibraryConfigDto::default()
        });
        let config = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(live_library),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(config);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        let persisted_dto = ConfigDto {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            library: Some(LibraryConfigDto {
                enabled: true,
                scan_directories: vec![directory],
                ..LibraryConfigDto::default()
            }),
            ..ConfigDto::default()
        };
        tokio::fs::write(&config_file, serde_saphyr::to_string(&persisted_dto).unwrap()).await.unwrap();

        // The persisted sources file holds an untrimmed selection
        // with an empty entry, as a hand edit can leave it. The
        // parse-only read applies the prepare normalization, so the
        // selection matches the directory name exactly.
        let sources_dto = SourcesConfigDto {
            inputs: vec![ConfigInputDto {
                name: Arc::from("musicin"),
                input_type: InputType::MusicLibrary,
                directories: vec![" music ".to_string(), String::new()],
                radio: None,
                ..ConfigInputDto::default()
            }],
            ..SourcesConfigDto::default()
        };
        tokio::fs::write(&sources_file, serde_saphyr::to_string(&sources_dto).unwrap()).await.unwrap();

        let inputs = super::persisted_source_inputs(&app).await.expect("persisted sources read");
        assert_eq!(inputs.len(), 1);
        let names: Vec<&str> = inputs[0].directories.iter().map(AsRef::as_ref).collect();
        assert_eq!(names, vec!["music"], "the parse-only read trims selections and drops empty entries");

        super::validate_sources_against_persisted_config(&app, &sources_dto)
            .await
            .expect("an untrimmed incoming selection matches after normalization");
    }

    #[test]
    fn filter_app_config_exposes_library_directory_names_without_config_read() {
        use shared::model::{LibraryConfigDto, LibraryContentType, LibraryDirectoryInfoDto, LibraryScanDirectoryDto};

        let dto = |path: &str, name: &str, content_type: LibraryContentType| LibraryScanDirectoryDto {
            path: path.to_string(),
            name: name.to_string(),
            content_type,
            ..LibraryScanDirectoryDto::default()
        };
        let mut app_config = AppConfigDto {
            config: ConfigDto {
                storage_dir: Some(String::from("storage")),
                library: Some(LibraryConfigDto {
                    scan_directories: vec![
                        dto("/secret/media", "", LibraryContentType::Music),
                        dto("/films", "films", LibraryContentType::Movie),
                    ],
                    ..LibraryConfigDto::default()
                }),
                ..ConfigDto::default()
            },
            ..AppConfigDto::default()
        };

        filter_app_config_by_permissions(&mut app_config, Some(Permission::SourceRead.into()), false, false);

        assert!(app_config.config.library.is_none(), "the config stays masked without ConfigRead");
        assert!(app_config.config.storage_dir.is_none());
        assert_eq!(
            app_config.library_directories,
            [
                LibraryDirectoryInfoDto { name: "media".to_string(), content_type: LibraryContentType::Music },
                LibraryDirectoryInfoDto { name: "films".to_string(), content_type: LibraryContentType::Movie },
            ]
        );

        let mut unauthorized = AppConfigDto {
            config: ConfigDto {
                library: Some(LibraryConfigDto {
                    scan_directories: vec![dto("/secret/media", "", LibraryContentType::Music)],
                    ..LibraryConfigDto::default()
                }),
                ..ConfigDto::default()
            },
            ..AppConfigDto::default()
        };
        filter_app_config_by_permissions(&mut unauthorized, Some(Permission::UserRead.into()), false, false);
        assert!(unauthorized.library_directories.is_empty(), "names need SourceRead");
    }

    #[test]
    fn library_directory_names_are_listed_without_web_auth() {
        use shared::model::{LibraryConfigDto, LibraryContentType, LibraryDirectoryInfoDto, LibraryScanDirectoryDto};

        let dto = |path: &str, name: &str, content_type: LibraryContentType| LibraryScanDirectoryDto {
            path: path.to_string(),
            name: name.to_string(),
            content_type,
            ..LibraryScanDirectoryDto::default()
        };
        let mut app_config = AppConfigDto {
            config: ConfigDto {
                library: Some(LibraryConfigDto {
                    scan_directories: vec![
                        dto("/secret/media", "", LibraryContentType::Music),
                        dto("/films", "films", LibraryContentType::Movie),
                    ],
                    ..LibraryConfigDto::default()
                }),
                ..ConfigDto::default()
            },
            ..AppConfigDto::default()
        };

        filter_app_config_by_permissions(&mut app_config, None, false, false);

        assert_eq!(
            app_config.library_directories,
            [
                LibraryDirectoryInfoDto { name: "media".to_string(), content_type: LibraryContentType::Music },
                LibraryDirectoryInfoDto { name: "films".to_string(), content_type: LibraryContentType::Movie },
            ]
        );
        assert!(app_config.config.library.is_some(), "the no-auth listing keeps the config itself");
    }

    async fn assert_origin_timeout_config_contract(
        app: &Arc<crate::api::model::AppState>,
        file: &std::path::Path,
        dto: &ConfigDto,
        router: &axum::Router,
    ) {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;
        let existing_worker_policy = app.hls.proxy.segment_worker_pool().policy();
        let frozen = existing_worker_policy.segment_timeout_ms(Some(2));
        for value in [
            serde_json::json!(2700),
            serde_json::json!("AUTO"),
            serde_json::json!("auto"),
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::Value::Null,
            serde_json::json!("unknown"),
        ] {
            let revision = super::read_file_revision(file.to_str().unwrap()).await.unwrap();
            let before = tokio::fs::read(&file).await.unwrap();
            let before_runtime = existing_worker_policy.timeouts.config();
            let mut body = serde_json::to_value(dto).unwrap();
            body["reverse_proxy"]["hls_cache"]["origin_segment_timeout_ms"] = value.clone();
            body["reverse_proxy"]["hls_cache"]["origin_manifest_timeout_ms"] = serde_json::json!(8000);
            let response = router
                .clone()
                .oneshot(
                    Request::builder()
                        .method("POST")
                        .uri("/config/main")
                        .header("content-type", "application/json")
                        .header(HEADER_IF_MATCH, revision)
                        .body(Body::from(serde_json::to_vec(&body).unwrap()))
                        .unwrap(),
                )
                .await
                .unwrap();
            let status = response.status();
            let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
            if value == serde_json::json!(2700)
                || value == serde_json::json!("AUTO")
                || value == serde_json::json!("auto")
            {
                assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));
                let expected = if value.is_number() { 2700 } else { 12000 };
                assert_eq!(existing_worker_policy.segment_timeout_ms(Some(12)), expected);
                assert_eq!(existing_worker_policy.manifest_timeout_ms(), 8000);
                let stored: ConfigDto =
                    serde_saphyr::from_str(&tokio::fs::read_to_string(&file).await.unwrap()).unwrap();
                let saved = stored.reverse_proxy.unwrap().hls_cache.unwrap();
                assert_eq!(saved.origin_segment_timeout_ms, existing_worker_policy.timeouts.config().segment);
                assert_eq!(saved.origin_manifest_timeout_ms.get(), 8000);
            } else {
                assert!(status.is_client_error(), "{status}");
                assert!(String::from_utf8_lossy(&bytes).contains("origin_segment_timeout_ms"));
                assert_eq!(tokio::fs::read(&file).await.unwrap(), before);
                assert_eq!(existing_worker_policy.timeouts.config(), before_runtime);
            }
        }
        assert_eq!(frozen, 2000);
    }

    #[test]
    fn require_matching_revision_rejects_missing_if_match_header() {
        let headers = HeaderMap::new();
        let response = require_matching_revision(&headers, "rev-a", HEADER_CONFIG_SOURCES_REVISION, "source.yml")
            .expect("missing if-match header must fail");
        assert_eq!(response.status(), StatusCode::PRECONDITION_REQUIRED);
    }

    #[test]
    fn require_matching_revision_accepts_exact_match() {
        let mut headers = HeaderMap::new();
        headers.insert(HEADER_IF_MATCH, HeaderValue::from_str("rev-a").expect("header value should be valid"));
        let result = require_matching_revision(&headers, "rev-a", HEADER_CONFIG_SOURCES_REVISION, "source.yml");
        assert!(result.is_none(), "exact revision match should be accepted");
    }

    fn make_test_api_proxy() -> ApiProxyConfigDto {
        ApiProxyConfigDto {
            server: vec![ApiProxyServerInfoDto {
                name: String::from("main"),
                protocol: String::from("http"),
                host: String::from("localhost"),
                port: None,
                timezone: String::from("UTC"),
                message: String::from("hello"),
                path: None,
            }],
            user: vec![TargetUserDto { target: String::from("target-a"), credentials: vec![] }],
            use_user_db: true,
            auth_error_status: 401,
            credential_generation: shared::model::CredentialGenerationDto::default(),
        }
    }

    #[test]
    fn filter_app_config_clears_unauthorized_sections() {
        let permissions: PermissionSet = Permission::ConfigRead.into();
        let mut app_config = AppConfigDto {
            config: ConfigDto { storage_dir: Some(String::from("storage")), ..ConfigDto::default() },
            sources: SourcesConfigDto {
                epg_sources: None,
                inputs: vec![],
                sources: vec![],
                provider: Some(vec![]),
                templates: Some(vec![]),
            },
            mappings: None,
            templates: Some(TemplateDefinitionDto::default()),
            api_proxy: Some(make_test_api_proxy()),
            subsonic_enabled: false,
            music_enabled: false,
            library_directories: Vec::new(),
        };

        filter_app_config_by_permissions(&mut app_config, Some(permissions), false, false);

        assert_eq!(app_config.config.storage_dir.as_deref(), Some("storage"));
        assert_eq!(app_config.sources, SourcesConfigDto::default());
        assert!(app_config.templates.is_none());

        let api_proxy = app_config.api_proxy.expect("api proxy should remain present");
        assert_eq!(api_proxy.server.len(), 1);
        assert_eq!(api_proxy.user, [] as [shared::model::TargetUserDto; 0]);
        assert!(api_proxy.use_user_db);
    }

    #[test]
    fn filter_api_proxy_keeps_user_and_sanitized_server_section_with_user_read() {
        let permissions: PermissionSet = Permission::UserRead.into();
        let mut api_proxy = make_test_api_proxy();

        filter_api_proxy_by_permissions(&mut api_proxy, permissions);

        assert_eq!(api_proxy.server.len(), 1);
        assert_eq!(api_proxy.server[0].name, "main");
        assert_eq!(api_proxy.server[0].protocol.len(), 0);
        assert_eq!(api_proxy.server[0].host.len(), 0);
        assert!(api_proxy.server[0].port.is_none());
        assert_eq!(api_proxy.server[0].timezone.len(), 0);
        assert_eq!(api_proxy.server[0].message.len(), 0);
        assert!(api_proxy.server[0].path.is_none());
        assert_eq!(api_proxy.user.len(), 1);
        assert!(!api_proxy.use_user_db);
        assert_eq!(api_proxy.auth_error_status, 403);
    }

    #[test]
    fn filter_api_proxy_keeps_sanitized_server_section_with_user_write() {
        let permissions: PermissionSet = Permission::UserWrite.into();
        let mut api_proxy = make_test_api_proxy();

        filter_api_proxy_by_permissions(&mut api_proxy, permissions);

        assert_eq!(api_proxy.server.len(), 1);
        assert_eq!(api_proxy.server[0].name, "main");
        assert_eq!(api_proxy.server[0].host.len(), 0);
        assert_eq!(api_proxy.user.len(), 0);
    }

    #[test]
    fn filter_api_proxy_clears_all_for_unrelated_permission() {
        let permissions: PermissionSet = Permission::SystemRead.into();
        let mut api_proxy = make_test_api_proxy();

        filter_api_proxy_by_permissions(&mut api_proxy, permissions);

        assert_eq!(api_proxy.server.len(), 0);
        assert_eq!(api_proxy.user.len(), 0);
        assert!(!api_proxy.use_user_db);
        assert_eq!(api_proxy.auth_error_status, 403);
    }

    #[test]
    fn filter_app_config_keeps_targets_and_clears_sources_for_user_read_without_source_read() {
        let permissions: PermissionSet = Permission::UserRead.into();
        let mut app_config = AppConfigDto {
            config: ConfigDto { storage_dir: Some(String::from("storage")), ..ConfigDto::default() },
            sources: SourcesConfigDto {
                epg_sources: None,
                inputs: vec![shared::model::ConfigInputDto {
                    name: Arc::from("secret-provider"),
                    url: String::from("http://secret-provider/get.php?username=foo&password=bar"),
                    ..Default::default()
                }],
                sources: vec![shared::model::ConfigSourceDto {
                    inputs: vec![Arc::from("secret-provider")],
                    targets: vec![shared::model::ConfigTargetDto {
                        id: 1,
                        enabled: false,
                        name: String::from("Default"),
                        curation: Some(
                            serde_json::from_value(
                                serde_json::json!({"tmdb": {"api": {"access_token": "discovery-secret"}}}),
                            )
                            .unwrap(),
                        ),
                        output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto {
                            filename: Some(String::from("secret.m3u")),
                            ..Default::default()
                        })],
                        filter: shared::model::ConfigTargetFilterDto {
                            processing: Some(String::from("group ~ 'secret'")),
                            ..Default::default()
                        },
                        watch: Some(vec![shared::model::ConfigWatchDto::channels("watch-expr")]),
                        mapping: Some(vec![String::from("mapping-name")]),
                        ..Default::default()
                    }],
                }],
                provider: Some(vec![]),
                templates: Some(vec![]),
            },
            mappings: None,
            templates: Some(TemplateDefinitionDto::default()),
            api_proxy: Some(make_test_api_proxy()),
            subsonic_enabled: false,
            music_enabled: false,
            library_directories: Vec::new(),
        };

        filter_app_config_by_permissions(&mut app_config, Some(permissions), false, false);

        assert_eq!(app_config.config.storage_dir, None);
        assert_eq!(app_config.sources.inputs.len(), 0);
        assert!(app_config.sources.provider.is_none());
        assert!(app_config.sources.templates.is_none());
        assert!(app_config.mappings.is_none());
        assert!(app_config.templates.is_none());
        assert_eq!(app_config.sources.sources.len(), 1);
        assert_eq!(app_config.sources.sources[0].inputs.len(), 0);
        assert_eq!(app_config.sources.sources[0].targets.len(), 1);

        let target = &app_config.sources.sources[0].targets[0];
        assert_eq!(target.name, "Default");
        assert_eq!(target.id, 1);
        assert_eq!(target.enabled, shared::model::ConfigTargetDto::default().enabled);
        assert_eq!(target.output.len(), 0);
        assert!(target.curation.is_none(), "identity-only access must not disclose discovery credentials");
        assert!(target.filter.is_empty());
        assert!(target.options.is_none());
        assert!(target.sort.is_none());
        assert!(target.rename.is_none());
        assert!(target.mapping.is_none());
        assert!(target.favourites.is_none());
        assert!(target.watch.is_none());

        let api_proxy = app_config.api_proxy.expect("api proxy should remain present");
        assert_eq!(api_proxy.server.len(), 1);
        assert_eq!(api_proxy.server[0].name, "main");
        assert_eq!(api_proxy.server[0].host.len(), 0);
        assert_eq!(api_proxy.user.len(), 1);
    }

    #[test]
    fn filter_app_config_exposes_subsonic_enabled_without_config_read() {
        let permissions: PermissionSet = Permission::UserRead.into();
        let mut app_config = AppConfigDto {
            config: ConfigDto {
                storage_dir: Some(String::from("storage")),
                subsonic: Some(shared::model::SubsonicConfigDto {
                    enabled: true,
                    ..shared::model::SubsonicConfigDto::default()
                }),
                ..ConfigDto::default()
            },
            ..AppConfigDto::default()
        };

        filter_app_config_by_permissions(&mut app_config, Some(permissions), true, false);

        assert_eq!(app_config.config.storage_dir, None, "config stays masked without ConfigRead");
        assert!(app_config.config.subsonic.is_none(), "the subsonic block stays masked without ConfigRead");
        let body = serde_json::to_value(&app_config).expect("app config should serialize");
        assert_eq!(body["subsonic_enabled"], serde_json::json!(true));
        assert_eq!(body["music_enabled"], serde_json::json!(true), "the music flag stays visible without ConfigRead");
    }

    #[test]
    fn filter_app_config_subsonic_enabled_comes_from_the_live_config() {
        let saved_on = |enabled: bool| AppConfigDto {
            config: ConfigDto {
                subsonic: Some(shared::model::SubsonicConfigDto {
                    enabled,
                    ..shared::model::SubsonicConfigDto::default()
                }),
                ..ConfigDto::default()
            },
            ..AppConfigDto::default()
        };

        let mut running_off = saved_on(true);
        filter_app_config_by_permissions(&mut running_off, Some(Permission::UserRead.into()), false, true);
        assert!(!running_off.subsonic_enabled, "the saved block must not set the live flag");
        assert!(running_off.music_enabled, "a usable music catalog sets the music flag without REST");

        let mut running_on = saved_on(false);
        filter_app_config_by_permissions(&mut running_on, Some(Permission::UserRead.into()), true, false);
        assert!(running_on.subsonic_enabled, "the live flag must not wait for the saved block");
        assert!(running_on.music_enabled, "the REST switch alone also marks music usable");
    }

    #[test]
    fn build_xtream_login_input_source_preserves_provider_context_for_provider_urls() {
        let provider = Arc::new(ConfigProvider::from(&ConfigProviderDto {
            name: "b1g".into(),
            urls: vec!["http://48392071.xyz".into(), "http://48392244.xyz".into()],
            provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
            dns: None,
        }));
        let request = XtreamLoginRequest {
            url: "provider://b1g".to_string(),
            username: "demo".to_string(),
            password: "secret".to_string(),
            providers: None,
        };

        let input_source = build_xtream_login_input_source(&request, std::slice::from_ref(&provider))
            .expect("provider url should resolve against runtime providers");

        assert_eq!(input_source.url, "provider://b1g/player_api.php?username=demo&password=secret");
        assert_eq!(input_source.provider.as_ref().map(|provider| provider.name.as_ref()), Some("b1g"));
    }

    fn snapshot_with_provider_proxy() -> (crate::model::ProxySnapshot, Arc<ConfigProvider>) {
        use crate::model::{
            proxy_fingerprints, Config, NamedProxyConfig, ProxyAssignments, ProxyClientSet, ProxyConfig,
            ProxySelection, ProxySnapshot, SourcesConfig,
        };
        use std::collections::HashMap;

        let provider = Arc::new(ConfigProvider::from(&ConfigProviderDto {
            name: "b1g".into(),
            urls: vec!["http://48392071.xyz".into()],
            provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
            dns: None,
        }));
        let sources = SourcesConfig { provider: vec![Arc::clone(&provider)], ..SourcesConfig::default() };
        let config = Config {
            proxies: vec![NamedProxyConfig {
                name: Arc::from("vpn"),
                direct: false,
                proxy: Some(ProxyConfig { url: "http://127.0.0.1:3128".to_string(), username: None, password: None }),
                providers: vec![Arc::from("b1g")],
                inputs: Vec::new(),
                aliases: Vec::new(),
            }],
            ..Config::default()
        };
        let assignments = ProxyAssignments::from_config(&config, &sources, true).expect("assignments");
        let mut clients = HashMap::new();
        for selection in [ProxySelection::Default, ProxySelection::Direct, ProxySelection::Named(Arc::from("vpn"))] {
            clients.insert(selection, Arc::new(ProxyClientSet::direct().expect("client set")));
        }
        let snapshot = ProxySnapshot::new(assignments, clients).with_fingerprints(proxy_fingerprints(&config));
        (snapshot, provider)
    }

    #[test]
    fn xtream_login_route_sends_a_plain_url_through_the_global_route() {
        use crate::model::ProxySelection;

        let (snapshot, _provider) = snapshot_with_provider_proxy();
        let route = xtream_login_route(&snapshot, None).expect("a login keeps a route");
        assert_eq!(route.selection, ProxySelection::Default);
    }

    #[test]
    fn xtream_login_source_keeps_the_provider_proxy_route() {
        use crate::model::ProxySelection;

        let (snapshot, provider) = snapshot_with_provider_proxy();
        let request = XtreamLoginRequest {
            url: "provider://b1g".to_string(),
            username: "demo".to_string(),
            password: "secret".to_string(),
            providers: None,
        };
        let input_source =
            build_xtream_login_input_source(&request, std::slice::from_ref(&provider)).expect("provider url resolves");
        let route = xtream_login_route(&snapshot, input_source.provider.as_ref()).expect("route");
        assert_eq!(route.selection, ProxySelection::Named(Arc::from("vpn")));

        // A retry that rebuilds the client for a DNS override reads this selection.
        assert_eq!(input_source.with_route(Some(&route)).proxy_selection(), &ProxySelection::Named(Arc::from("vpn")));
    }

    #[test]
    fn build_xtream_login_input_source_uses_request_providers_when_runtime_providers_are_missing() {
        let request = XtreamLoginRequest {
            url: "provider://strong".to_string(),
            username: "bubble".to_string(),
            password: "gum".to_string(),
            providers: Some(vec![ConfigProviderDto {
                name: "strong".into(),
                urls: vec!["http://strong.example".into()],
                provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
                dns: None,
            }]),
        };

        let input_source =
            build_xtream_login_input_source(&request, &[]).expect("request-scoped provider should resolve");

        assert_eq!(input_source.url, "provider://strong/player_api.php?username=bubble&password=gum");
        assert_eq!(input_source.provider.as_ref().map(|provider| provider.name.as_ref()), Some("strong"));
    }

    #[test]
    fn build_xtream_login_input_source_prefers_request_provider_when_names_collide() {
        let runtime_provider = Arc::new(ConfigProvider::from(&ConfigProviderDto {
            name: "strong".into(),
            urls: vec!["http://runtime.example".into()],
            provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
            dns: None,
        }));
        let request = XtreamLoginRequest {
            url: "provider://strong".to_string(),
            username: "bubble".to_string(),
            password: "gum".to_string(),
            providers: Some(vec![ConfigProviderDto {
                name: "strong".into(),
                urls: vec!["http://request.example".into()],
                provider_url_selection_policy: shared::model::ProviderUrlSelectionPolicy::default(),
                dns: None,
            }]),
        };

        let input_source = build_xtream_login_input_source(&request, &[runtime_provider])
            .expect("request-scoped provider should take precedence over runtime provider");

        assert_eq!(input_source.url, "provider://strong/player_api.php?username=bubble&password=gum");
        assert_eq!(input_source.provider.as_ref().map(|provider| provider.name.as_ref()), Some("strong"));
        assert_eq!(
            input_source.provider.as_ref().and_then(|provider| provider.urls.first()).map(std::convert::AsRef::as_ref),
            Some("http://request.example")
        );
    }

    #[tokio::test]
    async fn save_config_sources_uses_names_and_does_not_deadlock_on_mutation_lock() {
        use crate::api::model::create_test_app_state;
        use std::time::Duration;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let config_path = temp_dir.path().to_string_lossy().to_string();
        let sources_file = temp_dir.path().join("source.yml");
        let curation: shared::model::CurationConfigDto = serde_json::from_value(serde_json::json!({"enabled": false, "catalog_selection": "curated", "tmdb": {"api": {"access_token": "discovery-test-token"}, "trending": [{"kind": "movie", "time_window": "week", "limit": 37, "create_xtream_category": false}]}})).unwrap();
        let initial_sources = SourcesConfigDto {
            inputs: vec![shared::model::ConfigInputDto {
                name: "input1".into(),
                url: "http://example.com/playlist.m3u".to_string(),
                ..Default::default()
            }],
            sources: vec![shared::model::ConfigSourceDto {
                inputs: vec!["input1".into()],
                targets: vec![shared::model::ConfigTargetDto {
                    id: 1,
                    name: "target_1".to_string(),
                    curation: Some(curation.clone()),
                    output: vec![shared::model::TargetOutputDto::M3u(shared::model::M3uTargetOutputDto::default())],
                    ..Default::default()
                }],
            }],
            ..Default::default()
        };
        let yaml = serde_saphyr::to_string(&initial_sources).unwrap();
        tokio::fs::write(&sources_file, &yaml).await.unwrap();

        let test_config = crate::model::Config {
            backup_dir: Some(temp_dir.path().join("backup").to_string_lossy().to_string()),
            ..crate::model::Config::default()
        };
        let app_state = create_test_app_state(test_config);
        let mut paths = (*app_state.app_config.paths.load_full()).clone();
        paths.home_path.clone_from(&config_path);
        paths.config_path.clone_from(&config_path);
        paths.storage_path = config_path;
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        app_state.app_config.paths.store(Arc::new(paths));
        super::ConfigFile::load_sources(&app_state).await.unwrap();

        tuliprox_repository::save_target_bouquet(
            &app_state.app_config,
            "target_1",
            shared::model::TargetBouquetDto::new(
                shared::model::TargetBouquetMode::Whitelist,
                shared::model::PlaylistClusterBouquetDto {
                    live: Some(vec!["News".to_string()]),
                    vod: None,
                    series: None,
                },
            ),
        )
        .await
        .unwrap();

        let mut updated_sources = initial_sources;
        updated_sources.sources[0].targets[0].name = "target_renamed".to_string();

        let mut events = app_state.event_manager.get_event_channel();
        let previous_scope = app_state.app_config.sources.load().playlist_update_scope().revision();
        let rev = super::read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
        let mut headers = HeaderMap::new();
        headers.insert(HEADER_IF_MATCH, HeaderValue::from_str(&rev).unwrap());

        let save_future = super::save_config_sources(
            axum::extract::State(Arc::clone(&app_state)),
            headers.clone(),
            axum::Json(updated_sources.clone()),
        );
        let response = tokio::time::timeout(Duration::from_secs(5), save_future)
            .await
            .expect("save_config_sources must not deadlock");

        assert_eq!(response.into_response().status(), StatusCode::OK);
        let source_change = |event| matches!(event, super::EventMessage::ConfigChange(super::ConfigType::Sources));
        assert_eq!(
            std::iter::from_fn(|| events.try_recv().ok()).filter(|event| source_change(event.clone())).count(),
            1,
        );
        let mut stale_scope = HeaderMap::new();
        stale_scope.insert(HEADER_IF_MATCH, HeaderValue::from_str(&previous_scope).unwrap());
        assert_eq!(app_state.playlist_sources_for_request(&stale_scope).err(), Some(StatusCode::PRECONDITION_FAILED),);
        let rejected = super::save_config_sources(
            axum::extract::State(Arc::clone(&app_state)),
            headers,
            axum::Json(updated_sources),
        )
        .await;
        assert_eq!(rejected.into_response().status(), StatusCode::CONFLICT);
        assert!(!std::iter::from_fn(|| events.try_recv().ok()).any(source_change));
        assert!(!tuliprox_repository::target_bouquet_exists(temp_dir.path(), "target_1").await);
        assert!(!tuliprox_repository::target_bouquet_exists(temp_dir.path(), "target_renamed").await);
        let runtime_sources = app_state.app_config.sources.load();
        assert_eq!(runtime_sources.sources[0].targets[0].name, "target_renamed");
        assert_eq!(
            shared::model::CurationConfigDto::from(runtime_sources.sources[0].targets[0].curation.as_ref().unwrap()),
            curation
        );
        let saved: SourcesConfigDto =
            serde_saphyr::from_str(&tokio::fs::read_to_string(&sources_file).await.unwrap()).unwrap();
        assert_eq!(saved.sources[0].targets[0].curation.as_ref(), Some(&curation));
    }

    #[tokio::test]
    async fn config_scope_revision_requires_matching_inputs_and_membership() {
        use axum::body::to_bytes;
        use shared::utils::HEADER_PLAYLIST_SCOPE_REVISION;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_string_lossy().into_owned();
        let config_path = dir.path().join("config.yml");
        let sources_path = dir.path().join("source.yml");
        let batch_path = dir.path().join("batch.csv");
        tokio::fs::write(&config_path, "api:\n  host: 127.0.0.1\n  port: 8901\n").await.unwrap();
        tokio::fs::write(
            &batch_path,
            "#name;url;max_connections;priority;enabled\naccount;http://example.com/batch.m3u;1;0;true\n",
        )
        .await
        .unwrap();
        let displayed = serde_json::json!({
            "inputs": [
                {"name": "batch", "type": "m3u_batch", "url": format!("batch://{}", batch_path.display())},
                {"name": "a", "type": "m3u", "url": "http://example.com/a.m3u"},
                {"name": "b", "type": "m3u", "url": "http://example.com/b.m3u"}
            ],
            "sources": [{"inputs": ["batch", "a"], "targets": [{
                "name": "target", "filter": "Name ~ \".*\"", "output": [{"type": "m3u", "filename": "target.m3u"}]
            }]}]
        });
        tokio::fs::write(&sources_path, displayed.to_string()).await.unwrap();
        let app = crate::api::model::create_test_app_state(crate::model::Config::default());
        let mut paths = (*app.app_config.paths.load_full()).clone();
        paths.home_path.clone_from(&root);
        paths.config_path.clone_from(&root);
        paths.storage_path = root;
        paths.config_file_path = config_path.to_string_lossy().into_owned();
        paths.sources_file_path = sources_path.to_string_lossy().into_owned();
        paths.api_proxy_file_path = dir.path().join("api-proxy.yml").to_string_lossy().into_owned();
        let initial = crate::config_loader::read_initial_app_config(&mut paths, true, false, false).await.unwrap();
        app.app_config.paths.store(Arc::new(paths));
        app.app_config.sources.store(initial.sources.load_full());

        let revision = || app.app_config.sources.load().playlist_update_scope().revision();
        let startup_revision = revision();
        let response = super::get_config_common(&app, None).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[HEADER_PLAYLIST_SCOPE_REVISION], startup_revision);

        super::ConfigFile::load_sources(&app).await.unwrap();
        let reloaded_revision = revision();
        assert_ne!(startup_revision, reloaded_revision, "fixture must cover both batch ID allocations");
        let permissions = Some(PermissionSet::from(Permission::PlaylistRead));
        let response = super::get_config_common(&app, permissions).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[HEADER_PLAYLIST_SCOPE_REVISION], reloaded_revision);
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body: AppConfigDto = serde_json::from_slice(&body).unwrap();
        assert_eq!(body.sources.inputs.len(), 0);
        assert_eq!(body.sources.sources[0].targets[0].name, "target");

        let mut reordered = displayed.clone();
        reordered["inputs"].as_array_mut().unwrap().swap(1, 2);
        let mut reassigned = displayed;
        reassigned["sources"][0]["inputs"][1] = serde_json::json!("b");
        for changed in [reordered, reassigned] {
            tokio::fs::write(&sources_path, changed.to_string()).await.unwrap();
            let response = super::get_config_common(&app, permissions).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert!(!response.headers().contains_key(HEADER_PLAYLIST_SCOPE_REVISION));
            assert!(response.headers().contains_key(HEADER_CONFIG_SOURCES_REVISION));
        }
    }

    #[tokio::test]
    async fn public_api_proxy_config_keeps_servers_and_users_for_the_web_ui() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tempfile::TempDir;
        use tower::ServiceExt;

        let temp_dir = TempDir::new().unwrap();
        let api_proxy_file = temp_dir.path().join("api-proxy.yml");
        let stored = ApiProxyConfigDto {
            server: vec![ApiProxyServerInfoDto {
                name: "default".to_string(),
                protocol: "http".to_string(),
                host: "localhost".to_string(),
                ..ApiProxyServerInfoDto::default()
            }],
            user: vec![TargetUserDto { target: "target-a".to_string(), credentials: vec![] }],
            ..ApiProxyConfigDto::default()
        };
        tokio::fs::write(&api_proxy_file, serde_saphyr::to_string(&stored).unwrap()).await.unwrap();

        let app_state = crate::api::model::create_test_app_state(crate::model::Config::default());
        let mut paths = app_state.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp_dir.path().to_string_lossy().to_string();
        paths.api_proxy_file_path = api_proxy_file.to_string_lossy().to_string();
        app_state.app_config.paths.store(Arc::new(paths));

        // Auth is disabled, so the Web UI router serves `/config/apiproxy` from the public handler.
        let router = super::v1_api_config_register(axum::routing::Router::new()).with_state(Arc::clone(&app_state));
        let response =
            router.oneshot(Request::builder().uri("/config/apiproxy").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let returned: ApiProxyConfigDto = serde_json::from_slice(&body).unwrap();
        assert_eq!(returned.server.len(), 1);
        assert_eq!(returned.server[0].name, "default");
        assert_eq!(returned.user.len(), 1);
    }

    #[tokio::test]
    async fn api_proxy_reload_with_unreadable_user_db_keeps_published_users_and_music_state(
    ) -> Result<(), Box<dyn std::error::Error>> {
        use crate::{
            api::{config_file::ConfigFile, model::create_test_app_state},
            model::Config,
        };
        use shared::model::{ProxyUserCredentialsDto, TargetUserDto};

        let dir = tempfile::tempdir()?;
        let api_proxy_file = dir.path().join("api-proxy.yml");
        std::fs::write(
            &api_proxy_file,
            "server:\n  - name: main\n    protocol: http\n    host: localhost\n    port: 8901\n    timezone: UTC\n    message: ''\n    path: /\nuser:\n  - target: main\n    credentials:\n      - username: alice\n        password: alicepass\n",
        )?;
        std::fs::write(dir.path().join("source.yml"), "inputs: []\nsources: []\n")?;
        std::fs::write(dir.path().join("api_user.db"), b"garbage bytes that are not a user database".repeat(64))?;

        let app_state = create_test_app_state(Config {
            storage_dir: dir.path().join("storage").to_string_lossy().into_owned(),
            backup_dir: Some(dir.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        });
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
            paths.sources_file_path = dir.path().join("source.yml").to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        let published_dto = ApiProxyConfigDto {
            user: vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    ProxyUserCredentialsDto {
                        username: "alice".to_string(),
                        password: "alicepass".to_string(),
                        music_id: Some("alice-id".to_string()),
                        ..Default::default()
                    },
                    ProxyUserCredentialsDto {
                        username: "bob".to_string(),
                        password: "bobpass".to_string(),
                        music_id: Some("bob-id".to_string()),
                        ..Default::default()
                    },
                ],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy(crate::model::ApiProxyConfig::from(&published_dto))?;
        app_state.subsonic_users.seed_accounts_for_test(&[("alice", Some("alice-id")), ("bob", Some("bob-id"))]);
        app_state
            .subsonic_users
            .update("music:bob-id", |data| {
                data.set_starred("song-1".to_string(), 100);
                Ok(())
            })
            .await?;
        app_state.subsonic_users.flush_user("music:bob-id").await?;

        let result = ConfigFile::ApiProxy.reload(&api_proxy_file, &app_state).await;

        assert!(result.is_err(), "reload must fail on an unreadable user db: {result:?}");
        let published = app_state.app_config.api_proxy.load();
        let mut usernames: Vec<String> = published
            .as_ref()
            .map(|config| {
                config
                    .user
                    .iter()
                    .flat_map(|target| target.credentials.iter().map(|cred| cred.username.clone()))
                    .collect()
            })
            .unwrap_or_default();
        usernames.sort();
        assert_eq!(usernames, vec!["alice".to_string(), "bob".to_string()]);
        let kept = app_state.subsonic_users.snapshot("music:bob-id").await?;
        assert_eq!(kept.starred.get("song-1"), Some(&100), "bob music state stays after a rejected reload");
        Ok(())
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn plans_save_racing_user_delete_never_republishes_deleted_user() -> Result<(), Box<dyn std::error::Error>> {
        use crate::{api::model::create_test_app_state, auth::create_jwt_web_user, model::Config};
        use axum::{
            body::{to_bytes, Body},
            http::Request,
            Router,
        };
        use shared::model::{
            Permission, PlansConfigDto, ProxyUserCredentialsDto, UserId, UserPlanDto, WebAuthConfigDto, WebUiConfigDto,
        };
        use std::time::Duration;
        use tower::ServiceExt;

        let dir = tempfile::tempdir()?;
        let backup_dir = dir.path().join("backup");
        std::fs::create_dir_all(&backup_dir)?;
        let web_ui = WebUiConfigDto {
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "plans-race-test".to_owned(),
                secret: "plans-race-test-secret".to_owned(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let config = Config {
            web_ui: Some((&web_ui).into()),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            storage_dir: dir.path().to_string_lossy().into_owned(),
            ..Default::default()
        };
        let web_auth = config.web_ui.as_ref().unwrap().auth.as_ref().unwrap();
        let admin = create_jwt_web_user(
            web_auth,
            "admin",
            Permission::UserWrite | Permission::ConfigWrite,
            0,
            UserId::from("web:admin"),
        )?;

        let app_state = create_test_app_state(config);
        let api_proxy_file = dir.path().join("api-proxy.yml");
        std::fs::write(&api_proxy_file, b"")?;
        {
            let mut paths = (**app_state.app_config.paths.load()).clone();
            paths.config_path = dir.path().to_string_lossy().into_owned();
            paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
            app_state.app_config.paths.store(Arc::new(paths));
        }
        let published_dto = ApiProxyConfigDto {
            user: vec![TargetUserDto {
                target: "main".to_string(),
                credentials: vec![
                    ProxyUserCredentialsDto {
                        username: "alice".to_string(),
                        password: "alicepass".to_string(),
                        ui_enabled: true,
                        ..Default::default()
                    },
                    ProxyUserCredentialsDto {
                        username: "bob".to_string(),
                        password: "bobpass".to_string(),
                        ui_enabled: true,
                        ..Default::default()
                    },
                ],
            }],
            ..Default::default()
        };
        app_state.app_config.set_api_proxy(crate::model::ApiProxyConfig::from(&published_dto))?;

        let user_router =
            crate::api::endpoints::v1_api_user::v1_api_user_register_with_permissions(Router::new(), &app_state);
        let config_router = super::v1_api_config_register_with_permissions(&app_state);
        let router = user_router.merge(config_router).with_state(app_state.clone());

        let plans_path = crate::config_loader::plans_file_path(&api_proxy_file.to_string_lossy());
        let plans_guard = app_state.app_config.file_locks.write_lock(&plans_path).await;

        let plans_body = serde_json::to_string(&PlansConfigDto {
            plans: vec![UserPlanDto { name: "pro".to_string(), ..Default::default() }],
        })?;
        let plans_router = router.clone();
        let plans_admin = admin.clone();
        let plans_task = tokio::spawn(async move {
            plans_router
                .oneshot(
                    Request::builder()
                        .method("PUT")
                        .uri("/config/plans")
                        .header("Authorization", format!("Bearer {plans_admin}"))
                        .header("Content-Type", "application/json")
                        .body(Body::from(plans_body))
                        .expect("plans request builds"),
                )
                .await
        });
        // The plans save must reach the plans lock through the api-proxy
        // lock: while this task holds the plans lock, the api-proxy lock
        // stays taken by the waiting save.
        let locks = &app_state.app_config.file_locks;
        tokio::time::timeout(Duration::from_secs(5), async {
            while locks.try_write_lock(&api_proxy_file).await.is_ok() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("plans save must hold the api-proxy lock while it waits for the plans lock");

        let delete_router = router.clone();
        let delete_admin = admin.clone();
        let delete_task = tokio::spawn(async move {
            delete_router
                .oneshot(
                    Request::builder()
                        .method("DELETE")
                        .uri("/user/main/bob")
                        .header("Authorization", format!("Bearer {delete_admin}"))
                        .body(Body::empty())
                        .expect("delete request builds"),
                )
                .await
        });
        drop(plans_guard);

        let plans_response = tokio::time::timeout(Duration::from_secs(10), plans_task)
            .await
            .expect("plans save finished")
            .expect("plans request runs")?;
        assert_eq!(plans_response.status(), StatusCode::OK);
        let _ = to_bytes(plans_response.into_body(), 1024).await?;
        let delete_response = tokio::time::timeout(Duration::from_secs(10), delete_task)
            .await
            .expect("user delete finished")
            .expect("delete request runs")?;
        assert_eq!(delete_response.status(), StatusCode::OK);
        let _ = to_bytes(delete_response.into_body(), 1024).await?;

        let published = app_state.app_config.api_proxy.load();
        let published = published.as_ref().expect("published api proxy stays");
        let mut usernames: Vec<String> = published
            .user
            .iter()
            .flat_map(|target| target.credentials.iter().map(|cred| cred.username.clone()))
            .collect();
        usernames.sort();
        assert_eq!(usernames, vec!["alice".to_string()], "the deleted user never comes back");
        let plan_names: Vec<String> = published.plans.iter().map(|plan| plan.name.clone()).collect();
        assert_eq!(plan_names, vec!["pro".to_string()], "the plans save still applies");
        Ok(())
    }

    const CONFIG_ENDPOINT_SOURCE_YAML: &str = "inputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: default\n        filter: 'Group ~ \".*\"'\n        output:\n          - type: m3u\n";

    const CONFIG_ENDPOINT_VALID_MAPPING: &str =
        "mappings:\n  mapping:\n    - id: sports\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Group = \"Sports\"\n";

    async fn config_endpoint_app(dir: &std::path::Path, source_yaml: &str) -> Arc<crate::api::model::AppState> {
        let root = dir.to_string_lossy().into_owned();
        tokio::fs::write(dir.join("config.yml"), "api:\n  host: 127.0.0.1\n  port: 8901\n").await.unwrap();
        tokio::fs::write(dir.join("source.yml"), source_yaml).await.unwrap();
        tokio::fs::write(dir.join("api-proxy.yml"), "").await.unwrap();
        let app = crate::api::model::create_test_app_state(crate::model::Config::default());
        let mut paths = (*app.app_config.paths.load_full()).clone();
        paths.home_path.clone_from(&root);
        paths.config_path.clone_from(&root);
        paths.storage_path = root;
        paths.config_file_path = dir.join("config.yml").to_string_lossy().into_owned();
        paths.sources_file_path = dir.join("source.yml").to_string_lossy().into_owned();
        paths.api_proxy_file_path = dir.join("api-proxy.yml").to_string_lossy().into_owned();
        paths.mapping_file_path = Some(dir.join("mapping.yml").to_string_lossy().into_owned());
        paths.template_file_path = Some(dir.join("template.yml").to_string_lossy().into_owned());
        app.app_config.paths.store(Arc::new(paths));
        app
    }

    async fn config_endpoint_body(app: &Arc<crate::api::model::AppState>) -> (StatusCode, serde_json::Value) {
        use axum::body::to_bytes;
        let response = super::get_config_common(app, None).await;
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(serde_json::Value::Null))
    }

    fn assert_sources_unchanged(body: &serde_json::Value) {
        assert_eq!(body["sources"]["inputs"][0]["name"], "demo");
        assert_eq!(body["sources"]["sources"][0]["targets"][0]["name"], "default");
    }

    #[tokio::test]
    async fn config_endpoint_tolerates_broken_mapping_files() {
        let dir = tempfile::tempdir().unwrap();
        let app = config_endpoint_app(dir.path(), CONFIG_ENDPOINT_SOURCE_YAML).await;
        let mapping_path = dir.path().join("mapping.yml");
        let broken_mapper =
            "mappings:\n  mapping:\n    - id: broken\n      mapper:\n        - filter: 'Name ~ \".*\"'\n          script: |\n            @Name =\n";
        for (label, bytes) in [
            ("broken YAML", "mappings:\n  mapping:\n    - id: \"sports\n".as_bytes().to_vec()),
            ("broken mapper script", broken_mapper.as_bytes().to_vec()),
            ("invalid UTF-8", vec![0xff, 0xfe, 0x00, 0x61]),
        ] {
            tokio::fs::write(&mapping_path, &bytes).await.unwrap();
            let (status, body) = config_endpoint_body(&app).await;
            assert_eq!(status, StatusCode::OK, "{label} must not lock the Web UI");
            assert!(body["mappings"].is_null(), "{label} must answer with mappings null: {body}");
            assert_sources_unchanged(&body);
        }
    }

    #[tokio::test]
    async fn a_filter_of_the_main_config_is_checked_with_the_templates() {
        let dir = tempfile::tempdir().unwrap();
        let app = config_endpoint_app(dir.path(), CONFIG_ENDPOINT_SOURCE_YAML).await;
        let template = "templates:\n  - name: WANTED\n    value: Movies\n";
        tokio::fs::write(dir.path().join("template.yml"), template).await.unwrap();
        for (filter, accepted) in [
            ("Group = \"!WANTED!\"", true),
            ("Group = \"!MISSING!\"", false),
            ("Group = ", false),
            ("plugin.other.is_match()", false),
        ] {
            let filter = Some(filter.to_string());
            let player = shared::model::WebPlayerConfigDto { progress_filter: filter.clone(), ..Default::default() };
            let cfg = super::ConfigDto { web_player: Some(player), ..Default::default() };
            assert_eq!(super::compile_config_filters(&app, &cfg).await.is_ok(), accepted, "{filter:?}");
            let history = shared::model::StreamHistoryConfigDto { filter: filter.clone(), ..Default::default() };
            let proxy = shared::model::ReverseProxyConfigDto { stream_history: Some(history), ..Default::default() };
            let cfg = super::ConfigDto { reverse_proxy: Some(proxy), ..Default::default() };
            assert_eq!(super::compile_config_filters(&app, &cfg).await.is_ok(), accepted, "{filter:?}");
        }
    }

    #[tokio::test]
    async fn a_saved_filter_counts_without_a_reload() {
        std::env::set_var("TULIPROX_TEST_FILTER_GROUP", "Movies");
        let dir = tempfile::tempdir().unwrap();
        let app = config_endpoint_app(dir.path(), CONFIG_ENDPOINT_SOURCE_YAML).await;
        let config = |filter: Option<&str>| {
            let player =
                shared::model::WebPlayerConfigDto { progress_filter: filter.map(str::to_string), ..Default::default() };
            super::ConfigDto { web_player: Some(player), ..Default::default() }
        };
        let live = || app.app_config.config.load().web_player.as_ref().and_then(|p| p.progress_filter_text.clone());

        let sent = config(Some("Group = \"${env:TULIPROX_TEST_FILTER_GROUP}\""));
        super::apply_config_filters(&app, &super::compile_config_filters(&app, &sent).await.unwrap());
        assert_eq!(live().as_deref(), Some("Group = \"Movies\""));
        assert!(app.app_config.config.load().web_player.as_ref().unwrap().progress_filter.is_some());

        // The page gets the reference back, not the value.
        let mut read = config(Some("Group = \"Movies\""));
        super::restore_written_filters(&mut read, &sent);
        assert_eq!(read, sent);
        // A block text of the file ends with a line break, which reading cuts off.
        let block = config(Some("Group = \"${env:TULIPROX_TEST_FILTER_GROUP}\"\n"));
        let mut read = config(Some("Group = \"Movies\""));
        super::restore_written_filters(&mut read, &block);
        assert_eq!(read, block);
        let mut edited = config(Some("Group = \"Series\""));
        super::restore_written_filters(&mut edited, &sent);
        assert_eq!(edited, config(Some("Group = \"Series\"")), "an edit stays");
        let mut read = config(Some("Group = \"Movies\""));
        super::restore_written_filters(&mut read, &config(Some("Group = \"Movies\"")));
        assert_eq!(read, config(Some("Group = \"Movies\"")));

        let broken = config(Some("Group = \"${env:TULIPROX_TEST_FILTER_GROUP}\" AND Group ~ \"[\""));
        let message = super::compile_config_filters(&app, &broken).await.unwrap_err().to_string();
        assert!(!message.contains("Movies"), "{message}");

        super::apply_config_filters(&app, &super::compile_config_filters(&app, &config(None)).await.unwrap());
        assert_eq!(live(), None);
        assert!(app.app_config.config.load().web_player.as_ref().unwrap().progress_filter.is_none());
    }

    #[tokio::test]
    async fn config_endpoint_returns_mappings_for_a_valid_mapping_file() {
        let dir = tempfile::tempdir().unwrap();
        let app = config_endpoint_app(dir.path(), CONFIG_ENDPOINT_SOURCE_YAML).await;
        tokio::fs::write(dir.path().join("mapping.yml"), CONFIG_ENDPOINT_VALID_MAPPING).await.unwrap();
        let (status, body) = config_endpoint_body(&app).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["mappings"]["mappings"]["mapping"][0]["id"], "sports");
        assert_sources_unchanged(&body);
    }

    #[tokio::test]
    async fn config_endpoint_tolerates_broken_mapping_file_with_source_templates() {
        let dir = tempfile::tempdir().unwrap();
        let source_yaml = "templates:\n  - name: source_group\n    value: \"!mapping_group!\"\ninputs:\n  - name: demo\n    type: m3u\n    url: http://provider.example/test.m3u\nsources:\n  - inputs: [demo]\n    targets:\n      - name: default\n        filter: 'Group ~ \"!source_group!\"'\n        output:\n          - type: m3u\n";
        let app = config_endpoint_app(dir.path(), source_yaml).await;
        let broken_mapping =
            "mappings:\n  templates:\n    - name: mapping_group\n      value: Docs\n  mapping:\n    - id: \"sports\n";
        tokio::fs::write(dir.path().join("mapping.yml"), broken_mapping).await.unwrap();
        let (status, body) = config_endpoint_body(&app).await;
        assert_eq!(status, StatusCode::OK, "a source template from the broken mapping file must not lock the Web UI");
        assert!(body["mappings"].is_null(), "mappings must be null: {body}");
        assert_sources_unchanged(&body);
    }

    #[tokio::test]
    async fn a_main_save_after_a_page_round_trip_keeps_env_references() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use shared::model::{MessagingConfigDto, TelegramMessagingConfigDto};
        use tower::ServiceExt;

        std::env::set_var("TPH1_PORT", "18981");
        std::env::set_var("TPH1_WEB_SECRET", "web-secret-handler-1");
        std::env::set_var("TPH1_REWRITE", "0123456789abcdef0123456789abcdef");
        std::env::set_var("TPH1_BOT", "bot-token-handler-1");
        let temp = tempfile::tempdir().unwrap();
        let config_file = temp.path().join("config.yml");
        let sources_file = temp.path().join("source.yml");
        let yaml = format!(
            "api:\n  host: 127.0.0.1\n  port: ${{env:TPH1_PORT}}\nstorage_dir: {}\nbackup_dir: {}\nweb_ui:\n  auth:\n    issuer: test\n    secret: ${{env:TPH1_WEB_SECRET}}\nreverse_proxy:\n  rewrite_secret: ${{env:TPH1_REWRITE}}\n  geoip:\n    enabled: false\nmessaging:\n  telegram:\n    bot_token: ${{env:TPH1_BOT}}\n    chat_ids: [\"1\"]\n",
            temp.path().to_string_lossy(),
            temp.path().join("backup").to_string_lossy()
        );
        tokio::fs::write(&config_file, yaml).await.unwrap();
        tokio::fs::write(&sources_file, "inputs: []\nsources: []\n").await.unwrap();
        let messaging_dto = MessagingConfigDto {
            telegram: Some(TelegramMessagingConfigDto {
                bot_token: "bot-token-handler-1".to_string(),
                chat_ids: vec!["1".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let live = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            messaging: Some(crate::model::MessagingConfig::from(&messaging_dto)),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(live);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        paths.api_proxy_file_path = temp.path().join("api-proxy.yml").to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        let (status, mut body) = config_endpoint_body(&app).await;
        assert_eq!(status, StatusCode::OK);
        body["config"]["reverse_proxy"]["geoip"]["enabled"] = serde_json::json!(true);

        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(&app));
        let revision = super::read_file_revision(config_file.to_str().unwrap()).await.unwrap();
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&body["config"]).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));

        let text = tokio::fs::read_to_string(&config_file).await.unwrap();
        for reference in ["TPH1_PORT", "TPH1_WEB_SECRET", "TPH1_REWRITE", "TPH1_BOT"] {
            assert!(text.contains(&format!("${{env:{reference}}}")), "reference {reference} lost: {text}");
        }
        for resolved in ["web-secret-handler-1", "bot-token-handler-1", "0123456789abcdef0123456789abcdef"] {
            assert!(!text.contains(resolved), "resolved value written: {text}");
        }
        let reread =
            crate::config_loader::read_config_file(config_file.to_str().unwrap(), true, false).expect("reread");
        assert!(reread.is_geoip_enabled(), "the unrelated change is written: {text}");
        assert_eq!(reread.messaging.expect("messaging").telegram.expect("telegram").bot_token, "bot-token-handler-1");
        for name in ["TPH1_PORT", "TPH1_WEB_SECRET", "TPH1_REWRITE", "TPH1_BOT"] {
            std::env::remove_var(name);
        }
    }

    #[tokio::test]
    async fn a_sources_save_after_a_page_round_trip_keeps_env_references() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;

        for (name, value) in [
            ("TPH2_ALPHA_URL", "https://alpha.example/x"),
            ("TPH2_ALPHA_USER", "alpha-user-2"),
            ("TPH2_ALPHA_PASS", "alpha-pass-2"),
            ("TPH2_ALIAS_URL", "https://alias.example/x"),
            ("TPH2_ALIAS_USER", "alias-user-2"),
            ("TPH2_ALIAS_PASS", "alias-pass-2"),
            ("TPH2_BETA_PASS", "beta-pass-2"),
        ] {
            std::env::set_var(name, value);
        }
        let temp = tempfile::tempdir().unwrap();
        let config_file = temp.path().join("config.yml");
        let sources_file = temp.path().join("source.yml");
        tokio::fs::write(&config_file, "api:\n  host: 127.0.0.1\n  port: 8901\n").await.unwrap();
        let yaml = "inputs:\n  - name: alpha\n    type: xtream\n    url: ${env:TPH2_ALPHA_URL}\n    username: ${env:TPH2_ALPHA_USER}\n    password: ${env:TPH2_ALPHA_PASS}\n    aliases:\n      - name: alpha2\n        url: ${env:TPH2_ALIAS_URL}\n        username: ${env:TPH2_ALIAS_USER}\n        password: ${env:TPH2_ALIAS_PASS}\n  - name: beta\n    type: xtream\n    url: https://beta.example/x\n    username: betauser\n    password: ${env:TPH2_BETA_PASS}\nsources: []\n";
        tokio::fs::write(&sources_file, yaml).await.unwrap();
        let live = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app = crate::api::model::create_test_app_state(live);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        paths.api_proxy_file_path = temp.path().join("api-proxy.yml").to_string_lossy().into_owned();
        paths.template_file_path = Some(temp.path().join("template.yml").to_string_lossy().into_owned());
        paths.mapping_file_path = Some(temp.path().join("mapping.yml").to_string_lossy().into_owned());
        app.app_config.paths.store(Arc::new(paths));
        super::ConfigFile::load_sources(&app).await.unwrap();

        let (status, mut body) = config_endpoint_body(&app).await;
        assert_eq!(status, StatusCode::OK);
        let inputs = body["sources"]["inputs"].as_array().expect("inputs").clone();
        body["sources"]["inputs"] = serde_json::json!([inputs[1], inputs[0]]);

        let router = axum::Router::new()
            .route("/config/sources", axum::routing::post(super::save_config_sources))
            .with_state(Arc::clone(&app));
        let revision = super::read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/sources")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&body["sources"]).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));

        let text = tokio::fs::read_to_string(&sources_file).await.unwrap();
        for reference in [
            "TPH2_ALPHA_URL",
            "TPH2_ALPHA_USER",
            "TPH2_ALPHA_PASS",
            "TPH2_ALIAS_URL",
            "TPH2_ALIAS_USER",
            "TPH2_ALIAS_PASS",
            "TPH2_BETA_PASS",
        ] {
            assert!(text.contains(&format!("${{env:{reference}}}")), "reference {reference} lost: {text}");
        }
        for resolved in ["alpha-pass-2", "alias-pass-2", "beta-pass-2", "https://alpha.example/x"] {
            assert!(!text.contains(resolved), "resolved value written: {text}");
        }
        let raw: serde_json::Value = shared::utils::yaml_from_str(&text).expect("parse written sources");
        assert_eq!(raw["inputs"][0]["name"], "beta");
        assert_eq!(raw["inputs"][0]["password"], "${env:TPH2_BETA_PASS}");
        assert_eq!(raw["inputs"][1]["password"], "${env:TPH2_ALPHA_PASS}");
        assert_eq!(raw["inputs"][1]["aliases"][0]["password"], "${env:TPH2_ALIAS_PASS}");
        for name in [
            "TPH2_ALPHA_URL",
            "TPH2_ALPHA_USER",
            "TPH2_ALPHA_PASS",
            "TPH2_ALIAS_URL",
            "TPH2_ALIAS_USER",
            "TPH2_ALIAS_PASS",
            "TPH2_BETA_PASS",
        ] {
            std::env::remove_var(name);
        }
    }

    fn app_state(temp: &tempfile::TempDir, live: crate::model::Config) -> Arc<crate::api::model::AppState> {
        let app = crate::api::model::create_test_app_state(live);
        let mut paths = app.app_config.paths.load_full().as_ref().clone();
        paths.home_path = temp.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = temp.path().join("config.yml").to_string_lossy().into_owned();
        paths.sources_file_path = temp.path().join("source.yml").to_string_lossy().into_owned();
        paths.api_proxy_file_path = temp.path().join("api-proxy.yml").to_string_lossy().into_owned();
        paths.template_file_path = Some(temp.path().join("template.yml").to_string_lossy().into_owned());
        paths.mapping_file_path = Some(temp.path().join("mapping.yml").to_string_lossy().into_owned());
        app.app_config.paths.store(Arc::new(paths));
        app
    }

    #[tokio::test]
    async fn get_config_does_not_resolve_plugin_secrets_with_a_typed_port_reference() {
        for (name, value) in [
            ("TPHQ1_PORT", "18992"),
            ("TPHQ1_TOKEN", "plugin-token-hq1"),
            ("TPHQ1_REPO", "https://repo.example/hq1.json"),
            ("TPHQ1_MAX", "3"),
            ("TPHQ1_PTOKEN", "plugin-cfg-hq1"),
            ("TPHQ1_SIGN", "signing-secret-hq1"),
        ] {
            std::env::set_var(name, value);
        }
        let temp = tempfile::tempdir().unwrap();
        let yaml = format!(
            "api:\n  host: 127.0.0.1\n  port: ${{env:TPHQ1_PORT}}\nstorage_dir: {}\nbackup_dir: {}\nplugins:\n  repositories:\n    - id: first\n      name: First\n      url: ${{env:TPHQ1_REPO}}\n  plugins:\n    - id: demo\n      settings:\n        token: ${{env:TPHQ1_TOKEN}}\n",
            temp.path().to_string_lossy(),
            temp.path().join("backup").to_string_lossy()
        );
        tokio::fs::write(temp.path().join("config.yml"), yaml).await.unwrap();
        let sources_yaml = "inputs:\n  - name: alpha\n    type: plugin\n    max_connections: ${env:TPHQ1_MAX}\n    plugin: demo\n    plugin_config:\n      token: ${env:TPHQ1_PTOKEN}\n    options:\n      redirect_signing:\n        secret: ${env:TPHQ1_SIGN}\nsources: []\n";
        tokio::fs::write(temp.path().join("source.yml"), sources_yaml).await.unwrap();
        let live = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app = app_state(&temp, live);

        let (status, body) = config_endpoint_body(&app).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["config"]["api"]["port"], 18992);
        assert_eq!(body["config"]["plugins"]["plugins"][0]["settings"]["token"], "${env:TPHQ1_TOKEN}");
        assert_eq!(body["config"]["plugins"]["repositories"][0]["url"], "${env:TPHQ1_REPO}");
        assert_eq!(body["sources"]["inputs"][0]["plugin_config"]["token"], "${env:TPHQ1_PTOKEN}");
        assert_eq!(body["sources"]["inputs"][0]["options"]["redirect_signing"]["secret"], "${env:TPHQ1_SIGN}");
        let text = body.to_string();
        for resolved in ["plugin-token-hq1", "hq1.json", "plugin-cfg-hq1", "signing-secret-hq1"] {
            assert!(!text.contains(resolved), "resolved value in the answer: {text}");
        }
        for name in ["TPHQ1_PORT", "TPHQ1_TOKEN", "TPHQ1_REPO", "TPHQ1_MAX", "TPHQ1_PTOKEN", "TPHQ1_SIGN"] {
            std::env::remove_var(name);
        }
    }

    #[tokio::test]
    async fn save_config_restores_the_messaging_header_from_the_file() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use shared::model::{MessagingConfigDto, RestMessagingConfigDto};
        use tower::ServiceExt;

        std::env::set_var("TPHQ5_TOKEN", "tok-hq5-secret");
        let temp = tempfile::tempdir().unwrap();
        let config_file = temp.path().join("config.yml");
        let yaml = format!(
            "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: {}\nbackup_dir: {}\nmessaging:\n  rest:\n    url: http://hook.example\n    headers:\n      - \"Authorization:Bearer ${{env:TPHQ5_TOKEN}}\"\n",
            temp.path().to_string_lossy(),
            temp.path().join("backup").to_string_lossy()
        );
        tokio::fs::write(&config_file, yaml).await.unwrap();
        tokio::fs::write(temp.path().join("source.yml"), "inputs: []\nsources: []\n").await.unwrap();
        let messaging_dto = MessagingConfigDto {
            rest: Some(RestMessagingConfigDto {
                url: "http://hook.example".to_string(),
                headers: vec!["Authorization:Bearer tok-hq5-secret".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        };
        let live = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            messaging: Some(crate::model::MessagingConfig::from(&messaging_dto)),
            ..Default::default()
        };
        let app = app_state(&temp, live);

        let (status, body) = config_endpoint_body(&app).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(&app));
        let revision = super::read_file_revision(config_file.to_str().unwrap()).await.unwrap();
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&body["config"]).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));

        let text = tokio::fs::read_to_string(&config_file).await.unwrap();
        assert!(text.contains("${env:TPHQ5_TOKEN}"), "reference lost: {text}");
        assert!(!text.contains("tok-hq5-secret"), "resolved token written: {text}");
        std::env::remove_var("TPHQ5_TOKEN");
    }

    #[tokio::test]
    async fn save_config_accepts_references_in_the_checked_fields() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;

        std::env::set_var("TPHQ9_REWRITE", "0123456789abcdef0123456789abcdef");
        std::env::set_var("TPHQ9_TRUSTED", "10.0.0.0/8");
        std::env::set_var("TPHQ9_PURL", "http://proxy.example:8080");
        let temp = tempfile::tempdir().unwrap();
        let config_file = temp.path().join("config.yml");
        let yaml = format!(
            "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: {}\nbackup_dir: {}\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n",
            temp.path().to_string_lossy(),
            temp.path().join("backup").to_string_lossy()
        );
        tokio::fs::write(&config_file, yaml).await.unwrap();
        tokio::fs::write(temp.path().join("source.yml"), "inputs: []\nsources: []\n").await.unwrap();
        let live = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app = app_state(&temp, live);

        let (status, mut body) = config_endpoint_body(&app).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["config"]["reverse_proxy"]["rewrite_secret"] = serde_json::json!("${env:TPHQ9_REWRITE}");
        body["config"]["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["${env:TPHQ9_TRUSTED}"]);
        body["config"]["proxies"] = serde_json::json!([{"name": "vpn", "url": "${env:TPHQ9_PURL}"}]);

        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(&app));
        let revision = super::read_file_revision(config_file.to_str().unwrap()).await.unwrap();
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&body["config"]).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));

        let text = tokio::fs::read_to_string(&config_file).await.unwrap();
        for reference in ["TPHQ9_REWRITE", "TPHQ9_TRUSTED", "TPHQ9_PURL"] {
            assert!(text.contains(&format!("${{env:{reference}}}")), "reference {reference} lost: {text}");
        }
        for resolved in ["0123456789abcdef0123456789abcdef", "10.0.0.0/8", "proxy.example"] {
            assert!(!text.contains(resolved), "resolved value written: {text}");
        }
        for name in ["TPHQ9_REWRITE", "TPHQ9_TRUSTED", "TPHQ9_PURL"] {
            std::env::remove_var(name);
        }
    }

    async fn post_config_main(
        app: &Arc<crate::api::model::AppState>,
        config_file: &std::path::Path,
        mutate: &(dyn Fn(&mut serde_json::Value) + Sync),
    ) -> (StatusCode, String) {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;
        let (status, mut body) = config_endpoint_body(app).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        mutate(&mut body["config"]);
        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(app));
        let revision = super::read_file_revision(config_file.to_str().unwrap()).await.unwrap();
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&body["config"]).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).into_owned())
    }

    async fn checked_fields_app(
        yaml: &str,
    ) -> (tempfile::TempDir, std::path::PathBuf, Arc<crate::api::model::AppState>) {
        let temp = tempfile::tempdir().unwrap();
        let config_file = temp.path().join("config.yml");
        tokio::fs::write(&config_file, yaml).await.unwrap();
        tokio::fs::write(temp.path().join("source.yml"), "inputs: []\nsources: []\n").await.unwrap();
        let live = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app = app_state(&temp, live);
        (temp, config_file, app)
    }

    #[tokio::test]
    async fn save_config_keeps_trusted_proxies_with_only_a_reference() {
        std::env::set_var("TPHQ10_TRUSTED", "10.0.0.0/8");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
        let (_temp, config_file, app) = checked_fields_app(yaml).await;
        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["${env:TPHQ10_TRUSTED}"]);
        })
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = tokio::fs::read_to_string(&config_file).await.unwrap();
        assert!(text.contains("${env:TPHQ10_TRUSTED}"), "trusted reference lost: {text}");
        assert!(!text.contains("10.0.0.0/8"), "resolved trusted entry written: {text}");
        std::env::remove_var("TPHQ10_TRUSTED");
    }

    #[tokio::test]
    async fn save_config_fills_a_library_name_when_rewrite_secret_is_a_reference() {
        std::env::set_var("TPHQ11_REWRITE", "0123456789abcdef0123456789abcdef");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\nlibrary:\n  enabled: true\n  scan_directories:\n    - path: /media/movies\n";
        let (temp, config_file, app) = checked_fields_app(yaml).await;
        let movie_path = temp.path().join("movies");
        tokio::fs::create_dir(&movie_path).await.unwrap();
        let movie_path = movie_path.to_string_lossy().into_owned();
        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["reverse_proxy"]["rewrite_secret"] = serde_json::json!("${env:TPHQ11_REWRITE}");
            config["library"] = serde_json::json!({"enabled": true, "scan_directories": [{"path": movie_path}]});
        })
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = tokio::fs::read_to_string(&config_file).await.unwrap();
        assert!(text.contains("${env:TPHQ11_REWRITE}"), "rewrite reference lost: {text}");
        assert!(text.contains("name: movies"), "library name not filled: {text}");
        std::env::remove_var("TPHQ11_REWRITE");
    }

    #[tokio::test]
    async fn save_config_error_for_a_reference_holds_no_resolved_value() {
        std::env::set_var("TPHQ12_TRUSTED", "not-a-cidr-secret-value");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
        let (_temp, config_file, app) = checked_fields_app(yaml).await;
        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["${env:TPHQ12_TRUSTED}"]);
        })
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("reverse_proxy.trusted_proxies"), "field name missing: {body}");
        assert!(!body.contains("not-a-cidr-secret-value"), "resolved value in answer: {body}");
        std::env::remove_var("TPHQ12_TRUSTED");
    }

    #[tokio::test]
    async fn save_config_error_for_a_global_proxy_reference_holds_no_host_or_secret() {
        std::env::set_var("TPHQ20_PROXY", "ftp://user:secret@internal-proxy.corp:2121");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
        let (_temp, config_file, app) = checked_fields_app(yaml).await;
        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["proxy"] = serde_json::json!({"url": "${env:TPHQ20_PROXY}"});
        })
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("proxy.url"), "field name missing: {body}");
        assert!(!body.contains("internal-proxy.corp"), "resolved host in answer: {body}");
        assert!(!body.contains("secret"), "resolved secret in answer: {body}");
        std::env::remove_var("TPHQ20_PROXY");
    }

    #[tokio::test]
    async fn save_config_error_for_a_named_proxy_reference_holds_no_host_or_secret() {
        std::env::set_var("TPHQ21_PROXY", "ftp://user:secret@internal-proxy.corp:2121");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
        let (_temp, config_file, app) = checked_fields_app(yaml).await;
        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["proxies"] = serde_json::json!([{"name": "vpn", "url": "${env:TPHQ21_PROXY}"}]);
        })
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("proxies.url"), "field name missing: {body}");
        assert!(!body.contains("internal-proxy.corp"), "resolved host in answer: {body}");
        assert!(!body.contains("secret"), "resolved secret in answer: {body}");
        std::env::remove_var("TPHQ21_PROXY");
    }

    #[tokio::test]
    async fn save_config_error_for_an_opaque_proxy_reference_holds_no_scheme() {
        std::env::set_var("OPAQUE_PROXY_URL", "sensitivecredential:opaque");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
        let (_temp, config_file, app) = checked_fields_app(yaml).await;
        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["proxy"] = serde_json::json!({"url": "${env:OPAQUE_PROXY_URL}"});
        })
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("proxy.url"), "field name missing: {body}");
        assert!(!body.contains("sensitivecredential"), "resolved scheme in answer: {body}");
        assert!(!body.contains("opaque"), "resolved text in answer: {body}");
        std::env::remove_var("OPAQUE_PROXY_URL");
    }

    #[tokio::test]
    async fn save_config_error_without_reference_next_to_a_valid_reference_keeps_its_text() {
        std::env::set_var("VALID_TRUSTED_PROXY", "10.0.0.0/8");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
        let (_temp, config_file, app) = checked_fields_app(yaml).await;
        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["reverse_proxy"]["rewrite_secret"] = serde_json::json!("abc");
            config["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["${env:VALID_TRUSTED_PROXY}"]);
        })
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("Hex string must be exactly 32 characters"), "own error text missing: {body}");
        assert!(!body.contains("The value behind the reference"), "valid reference named: {body}");
        std::env::remove_var("VALID_TRUSTED_PROXY");
    }

    #[test]
    fn restore_checked_field_refs_prefers_a_reference_over_the_same_literal() {
        use shared::model::ReverseProxyConfigDto;
        std::env::set_var("CANON_TRUSTED_PROXY", "10.0.0.2");
        let mut prepared = ConfigDto {
            reverse_proxy: Some(ReverseProxyConfigDto {
                trusted_proxies: Some(vec!["10.0.0.2/32".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let written = ConfigDto {
            reverse_proxy: Some(ReverseProxyConfigDto {
                trusted_proxies: Some(vec!["${env:CANON_TRUSTED_PROXY}".to_string(), "10.0.0.2".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        super::restore_checked_field_refs(&mut prepared, &written);
        assert_eq!(
            prepared.reverse_proxy.expect("reverse proxy").trusted_proxies,
            Some(vec!["${env:CANON_TRUSTED_PROXY}".to_string()])
        );
        std::env::remove_var("CANON_TRUSTED_PROXY");
    }

    #[test]
    fn restore_checked_field_refs_keeps_empty_trusted_proxy_reference() {
        use shared::model::ReverseProxyConfigDto;
        std::env::set_var("EMPTY_TRUSTED_PROXY_ONLY", "");
        std::env::set_var("EMPTY_TRUSTED_PROXY_MIX", "");

        let mut prepared_only = ConfigDto {
            reverse_proxy: Some(ReverseProxyConfigDto { trusted_proxies: None, ..Default::default() }),
            ..Default::default()
        };
        let written_only = ConfigDto {
            reverse_proxy: Some(ReverseProxyConfigDto {
                trusted_proxies: Some(vec!["${env:EMPTY_TRUSTED_PROXY_ONLY}".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        super::restore_checked_field_refs(&mut prepared_only, &written_only);
        assert_eq!(
            prepared_only.reverse_proxy.expect("reverse proxy").trusted_proxies,
            Some(vec!["${env:EMPTY_TRUSTED_PROXY_ONLY}".to_string()])
        );

        let mut prepared_mix = ConfigDto {
            reverse_proxy: Some(ReverseProxyConfigDto {
                trusted_proxies: Some(vec!["10.0.0.2/32".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        let written_mix = ConfigDto {
            reverse_proxy: Some(ReverseProxyConfigDto {
                trusted_proxies: Some(vec!["10.0.0.2".to_string(), "${env:EMPTY_TRUSTED_PROXY_MIX}".to_string()]),
                ..Default::default()
            }),
            ..Default::default()
        };
        super::restore_checked_field_refs(&mut prepared_mix, &written_mix);
        assert_eq!(
            prepared_mix.reverse_proxy.expect("reverse proxy").trusted_proxies,
            Some(vec!["10.0.0.2/32".to_string(), "${env:EMPTY_TRUSTED_PROXY_MIX}".to_string()])
        );
        std::env::remove_var("EMPTY_TRUSTED_PROXY_ONLY");
        std::env::remove_var("EMPTY_TRUSTED_PROXY_MIX");
    }

    #[tokio::test]
    async fn save_config_keeps_trusted_proxies_when_reference_resolves_to_empty() {
        std::env::set_var("EMPTY_TRUSTED_SAVE_ONLY", "");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
        let (_temp, config_file, app) = checked_fields_app(yaml).await;

        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["${env:EMPTY_TRUSTED_SAVE_ONLY}"]);
        })
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = tokio::fs::read_to_string(&config_file).await.unwrap();
        assert!(text.contains("${env:EMPTY_TRUSTED_SAVE_ONLY}"), "empty trusted proxy ref dropped: {text}");

        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["reverse_proxy"]["trusted_proxies"] =
                serde_json::json!(["10.0.0.2", "${env:EMPTY_TRUSTED_SAVE_ONLY}"]);
        })
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let text = tokio::fs::read_to_string(&config_file).await.unwrap();
        assert!(text.contains("${env:EMPTY_TRUSTED_SAVE_ONLY}"), "empty ref beside literal dropped: {text}");
        assert!(text.contains("10.0.0.2/32"), "valid literal missing: {text}");
        std::env::remove_var("EMPTY_TRUSTED_SAVE_ONLY");
    }

    #[tokio::test]
    async fn save_config_error_with_valid_proxy_url_ref_does_not_blame_url_for_other_fields() {
        std::env::set_var("GOOD_PROXY_URL_CREDS", "http://proxy.example:8080");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
        let (_temp, config_file, app) = checked_fields_app(yaml).await;

        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["proxy"] = serde_json::json!({"url": "${env:GOOD_PROXY_URL_CREDS}", "username": "alice"});
        })
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("Proxy credentials missing"), "expected credential error: {body}");
        assert!(!body.contains("proxy.url"), "valid url ref blamed: {body}");

        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["proxies"] = serde_json::json!([{"name": "", "url": "${env:GOOD_PROXY_URL_CREDS}"}]);
        })
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("Proxy name missing"), "expected proxy name error: {body}");
        assert!(!body.contains("proxies.url"), "valid url ref blamed: {body}");

        std::env::remove_var("GOOD_PROXY_URL_CREDS");
    }

    #[tokio::test]
    async fn save_config_error_names_a_wrong_literal_before_a_wrong_reference_and_no_resolved_value() {
        std::env::set_var("BAD_LATER_PROXY_URL", "ftp://secret-user:secret-pass@bad-proxy.corp:2121");
        std::env::set_var("BAD_TRUSTED_CIDR", "not-an-ip");
        std::env::set_var("BAD_REWRITE_FIRST", "too-short-secret");
        let yaml = "api:\n  host: 127.0.0.1\n  port: 8901\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\n  geoip:\n    enabled: false\n";
        let (_temp, config_file, app) = checked_fields_app(yaml).await;

        // Earlier literal sleep_timer_mins fails before later invalid proxy.url reference.
        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["sleep_timer_mins"] = serde_json::json!(0);
            config["proxy"] = serde_json::json!({"url": "${env:BAD_LATER_PROXY_URL}"});
        })
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("sleep_timer_mins"), "first failing literal field missing: {body}");
        assert!(!body.contains("proxy.url"), "later ref field blamed: {body}");
        assert!(!body.contains("bad-proxy.corp"), "resolved value leaked: {body}");

        // Earlier literal trusted_proxies entry fails before later invalid reference with same text.
        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["reverse_proxy"]["trusted_proxies"] = serde_json::json!(["not-an-ip", "${env:BAD_TRUSTED_CIDR}"]);
        })
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(
            body.contains("Invalid reverse_proxy.trusted_proxies entry 'not-an-ip'"),
            "literal entry error missing: {body}"
        );
        assert!(!body.contains("The value behind the reference"), "later ref entry blamed: {body}");

        // A wrong literal is named before a wrong reference, wherever it stands.
        let (status, body) = post_config_main(&app, &config_file, &|config| {
            config["reverse_proxy"]["rewrite_secret"] = serde_json::json!("${env:BAD_REWRITE_FIRST}");
            config["proxy"] = serde_json::json!({"url": "not-a-url"});
        })
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert!(body.contains("Invalid proxy URL"), "wrong literal missing: {body}");
        assert!(!body.contains("too-short-secret"), "resolved value leaked: {body}");

        for name in ["BAD_LATER_PROXY_URL", "BAD_TRUSTED_CIDR", "BAD_REWRITE_FIRST"] {
            std::env::remove_var(name);
        }
    }

    #[tokio::test]
    async fn save_sources_with_a_typed_reference_restores_the_signing_secret() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;

        for (name, value) in [("TPHQD_MAX", "3"), ("TPHQD_PASS", "alpha-pass-hqd")] {
            std::env::set_var(name, value);
        }
        let temp = tempfile::tempdir().unwrap();
        tokio::fs::write(temp.path().join("config.yml"), "api:\n  host: 127.0.0.1\n  port: 8901\n").await.unwrap();
        let sources_file = temp.path().join("source.yml");
        let sources_yaml = "inputs:\n  - name: alpha\n    type: xtream\n    url: https://alpha.example/x\n    username: alphauser\n    password: ${env:TPHQD_PASS}\n    max_connections: ${env:TPHQD_MAX}\n    options:\n      redirect_signing:\n        secret: signing-secret-hqd\nsources: []\n";
        tokio::fs::write(&sources_file, sources_yaml).await.unwrap();
        let live = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app = app_state(&temp, live);
        super::ConfigFile::load_sources(&app).await.unwrap();

        let (status, body) = config_endpoint_body(&app).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let router = axum::Router::new()
            .route("/config/sources", axum::routing::post(super::save_config_sources))
            .with_state(Arc::clone(&app));
        let revision = super::read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/sources")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&body["sources"]).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));

        let text = tokio::fs::read_to_string(&sources_file).await.unwrap();
        assert!(text.contains("signing-secret-hqd"), "masked signing secret was not restored: {text}");
        assert!(text.contains("${env:TPHQD_MAX}"), "typed reference lost: {text}");
        assert!(text.contains("${env:TPHQD_PASS}"), "password reference lost: {text}");
        assert!(!text.contains("alpha-pass-hqd"), "resolved password written: {text}");
        for name in ["TPHQD_MAX", "TPHQD_PASS"] {
            std::env::remove_var(name);
        }
    }

    #[tokio::test]
    async fn a_sources_save_with_inline_templates_and_a_password_reference_succeeds() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;

        std::env::set_var("INLINE_PASS", "inline-pass-value");
        let temp = tempfile::tempdir().unwrap();
        tokio::fs::write(temp.path().join("config.yml"), "api:\n  host: 127.0.0.1\n  port: 8901\n").await.unwrap();
        let sources_file = temp.path().join("source.yml");
        let sources_yaml = "inputs:\n  - name: alpha\n    type: xtream\n    url: https://alpha.example/x\n    username: alphauser\n    password: old-pass\nsources:\n  - inputs: [alpha]\n    targets:\n      - name: default\n        output:\n          - type: m3u\n";
        tokio::fs::write(&sources_file, sources_yaml).await.unwrap();
        tokio::fs::write(temp.path().join("template.yml"), "templates: []\n").await.unwrap();
        let live = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app = app_state(&temp, live);
        super::ConfigFile::load_sources(&app).await.unwrap();

        let (status, body) = config_endpoint_body(&app).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let mut sources_body = body["sources"].clone();
        sources_body["templates"] = serde_json::json!([{"name": "inline_group", "value": "Sports"}]);
        sources_body["inputs"][0]["password"] = serde_json::json!("${env:INLINE_PASS}");

        let router = axum::Router::new()
            .route("/config/sources", axum::routing::post(super::save_config_sources))
            .with_state(Arc::clone(&app));
        let revision = super::read_file_revision(sources_file.to_str().unwrap()).await.unwrap();
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/sources")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&sources_body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));

        let text = tokio::fs::read_to_string(&sources_file).await.unwrap();
        assert!(text.contains("${env:INLINE_PASS}"), "password reference lost: {text}");
        assert!(!text.contains("inline-pass-value"), "resolved password written: {text}");
        let template_text = tokio::fs::read_to_string(temp.path().join("template.yml")).await.unwrap();
        assert!(template_text.contains("inline_group"), "inline template not moved: {template_text}");
        assert!(!text.contains("inline_group"), "inline template duplicated in sources: {text}");
        std::env::remove_var("INLINE_PASS");
    }

    #[tokio::test]
    async fn a_main_save_repairs_a_broken_config_file() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use tower::ServiceExt;

        std::env::set_var("REPAIR_BOT", "repair-bot-token");
        let temp = tempfile::tempdir().unwrap();
        let config_file = temp.path().join("config.yml");
        let yaml = format!(
            "api:\n  host: 127.0.0.1\n  port: 8901\nstorage_dir: {}\nbackup_dir: {}\nreverse_proxy:\n  rewrite_secret: 00112233445566778899aabbccddeeff\nmessaging:\n  telegram:\n    bot_token: ${{env:REPAIR_BOT}}\n    chat_ids: [\"1\"]\n",
            temp.path().to_string_lossy(),
            temp.path().join("backup").to_string_lossy()
        );
        tokio::fs::write(&config_file, &yaml).await.unwrap();
        tokio::fs::write(temp.path().join("source.yml"), "inputs: []\nsources: []\n").await.unwrap();
        let live = crate::model::Config {
            backup_dir: Some(temp.path().join("backup").to_string_lossy().into_owned()),
            ..Default::default()
        };
        let app = app_state(&temp, live);

        let (status, mut body) = config_endpoint_body(&app).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["config"]["reverse_proxy"] = serde_json::json!({"rewrite_secret": "0123456789abcdef0123456789abcdef"});
        body["config"]["messaging"] = serde_json::json!({"telegram": {"bot_token": "********", "chat_ids": ["1"]}});
        // The file breaks after the page was loaded; the save must still go
        // through and write the repaired values.
        let broken = yaml.replace("00112233445566778899aabbccddeeff", "short");
        tokio::fs::write(&config_file, broken).await.unwrap();

        let router = axum::Router::new()
            .route("/config/main", axum::routing::post(super::save_config_main))
            .with_state(Arc::clone(&app));
        let revision = super::read_file_revision(config_file.to_str().unwrap()).await.unwrap();
        let response = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("content-type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&body["config"]).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&bytes));

        let text = tokio::fs::read_to_string(&config_file).await.unwrap();
        assert!(text.contains("0123456789abcdef0123456789abcdef"), "repair not written: {text}");
        assert!(text.contains("${env:REPAIR_BOT}"), "bot reference lost: {text}");
        assert!(!text.contains("repair-bot-token"), "resolved token written: {text}");
        std::env::remove_var("REPAIR_BOT");
    }

    /// Configures an Xtream input with one alias and stores one alias check observation for it.
    fn seed_alias_observation(app: &crate::api::model::AppState) {
        use shared::model::{ProviderAccountIdentity, ProviderAccountInfoSource, ProxyUserStatus};
        use tuliprox_core::model::{ConfigInput, ConfigInputAlias, SourcesConfig};
        use tuliprox_repository::ProviderAccountObservationCommit;

        let alias = ConfigInputAlias {
            id: 2,
            name: Arc::from("backup_alias"),
            url: "http://provider.example".to_string(),
            username: Some("secret-user".to_string()),
            password: Some("secret-pass".to_string()),
            priority: 1,
            max_connections: 3,
            exp_date: Some(1_800_000_000),
            enabled: true,
            account_disabled_reason: None,
            stalker: None,
        };
        let input = Arc::new(ConfigInput {
            id: 1,
            name: Arc::from("xtream_main"),
            url: "http://provider.example".to_string(),
            username: Some("root-user".to_string()),
            password: Some("root-pass".to_string()),
            max_connections: 2,
            enabled: true,
            aliases: Some(vec![alias]),
            ..Default::default()
        });
        let sources = SourcesConfig { inputs: vec![input], ..Default::default() };
        app.app_config.sources.store(Arc::new(sources));

        let alias_identity =
            ProviderAccountIdentity::new("http://provider.example", Some("secret-user"), Some("secret-pass"));
        assert!(app
            .provider_account_info
            .mark_alias_check_attempt(
                &app.app_config.sources,
                "xtream_main",
                "backup_alias",
                alias_identity,
                1_700_000_100
            )
            .unwrap());
        let outcome = app
            .provider_account_info
            .commit_observation(
                &app.app_config.sources,
                Some("xtream_main"),
                "backup_alias",
                alias_identity,
                ProviderAccountObservationCommit {
                    status: Some(ProxyUserStatus::Active),
                    exp_date: Some(1_800_000_500),
                    max_connections: Some(1),
                    active_connections: Some(1),
                    source: ProviderAccountInfoSource::AliasCheck,
                    observed_at: 1_700_000_200,
                },
            )
            .unwrap();
        assert!(outcome.committed);
    }

    async fn provider_account_info_request(
        router: axum::Router,
        method: &str,
        token: &str,
    ) -> axum::response::Response {
        use tower::ServiceExt;

        let request = axum::http::Request::builder()
            .method(method)
            .uri("/config/provider-account-info")
            .header("Authorization", format!("Bearer {token}"))
            .body(axum::body::Body::empty())
            .unwrap();
        router.oneshot(request).await.unwrap()
    }

    #[tokio::test]
    async fn provider_account_info_endpoint_returns_fields_without_credentials_or_head_side_effects() {
        use crate::auth::create_jwt_web_user;
        use axum::body::to_bytes;
        use shared::model::{
            ProviderAccountInfoDto, ProviderAccountInfoSource, ProxyUserStatus, UserId, WebAuthConfigDto,
            WebUiConfigDto,
        };

        let temp = tempfile::tempdir().unwrap();
        let app = config_endpoint_app(temp.path(), CONFIG_ENDPOINT_SOURCE_YAML).await;

        let web_ui_dto = WebUiConfigDto {
            enabled: true,
            auth: Some(WebAuthConfigDto {
                enabled: true,
                issuer: "tuliprox-test".to_string(),
                secret: "test-secret-0123456789abcdef0123".to_string(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let web_ui: tuliprox_core::model::WebUiConfig = (&web_ui_dto).into();
        let web_auth = web_ui.auth.as_ref().unwrap().clone();
        let mut cfg = (*app.app_config.config.load_full()).clone();
        cfg.web_ui = Some(web_ui);
        app.app_config.config.store(Arc::new(cfg));

        seed_alias_observation(&app);
        let snapshot_before = app.provider_account_info.snapshot();

        let source_token =
            create_jwt_web_user(&web_auth, "reader", Permission::SourceRead.into(), 0, UserId::from("web:reader"))
                .unwrap();
        let playlist_token = create_jwt_web_user(
            &web_auth,
            "playlist",
            Permission::PlaylistRead.into(),
            0,
            UserId::from("web:playlist"),
        )
        .unwrap();

        let router = super::v1_api_config_register_with_permissions(&app).with_state(Arc::clone(&app));

        let forbidden = provider_account_info_request(router.clone(), "GET", &playlist_token).await;
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN);

        let head_resp = provider_account_info_request(router.clone(), "HEAD", &source_token).await;
        assert_eq!(head_resp.status(), StatusCode::OK);
        let head_body = to_bytes(head_resp.into_body(), usize::MAX).await.unwrap();
        assert!(head_body.is_empty());
        assert_eq!(app.provider_account_info.snapshot(), snapshot_before);

        let ok_resp = provider_account_info_request(router, "GET", &source_token).await;
        assert_eq!(ok_resp.status(), StatusCode::OK);
        assert_eq!(
            ok_resp.headers().get(axum::http::header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
            Some("private, no-store")
        );
        let bytes = to_bytes(ok_resp.into_body(), usize::MAX).await.unwrap();
        let raw_json = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(!raw_json.contains("identity_hash"));
        assert!(!raw_json.contains("secret-user"));
        assert!(!raw_json.contains("secret-pass"));
        assert!(!raw_json.contains("root-pass"));

        let parsed: Vec<ProviderAccountInfoDto> = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed.len(), 1);
        let entry = &parsed[0];
        assert_eq!(entry.input_name, "xtream_main");
        assert_eq!(entry.account_name, "backup_alias");
        assert_eq!(entry.status, Some(ProxyUserStatus::Active));
        assert_eq!(entry.exp_date, Some(1_800_000_500));
        assert_eq!(entry.max_connections, Some(1));
        assert_eq!(entry.active_connections, Some(1));
        assert_eq!(entry.source, Some(ProviderAccountInfoSource::AliasCheck));
        assert_eq!(entry.observed_at, Some(1_700_000_200));
        assert_eq!(entry.last_check_at, Some(1_700_000_100));
        assert_eq!(entry.last_check_error, None);
    }

    #[test]
    fn a_mask_over_a_blank_stored_secret_is_reported_for_every_field() {
        use shared::model::{
            ArtistImagesConfigDto, ReverseProxyConfigDto, SubsonicConfigDto, WebAuthConfigDto, WebUiConfigDto,
            REDACTED_SECRET,
        };

        let with_key = |key: &str| ConfigDto {
            subsonic: Some(SubsonicConfigDto {
                artist_images: ArtistImagesConfigDto { fanart_api_key: Some(key.to_string()), ..Default::default() },
                ..Default::default()
            }),
            ..ConfigDto::default()
        };
        let mut subsonic = with_key(REDACTED_SECRET);
        super::restore_subsonic_secrets_from_written(&mut subsonic, &with_key(""));
        assert_eq!(super::masked_field_without_stored_value(&subsonic), Some("a subsonic secret"));

        let jwt = ConfigDto {
            web_ui: Some(WebUiConfigDto {
                auth: Some(WebAuthConfigDto { secret: REDACTED_SECRET.to_string(), ..Default::default() }),
                ..Default::default()
            }),
            ..ConfigDto::default()
        };
        assert_eq!(super::masked_field_without_stored_value(&jwt), Some("web_ui.auth.secret"));

        let rewrite = ConfigDto {
            reverse_proxy: Some(ReverseProxyConfigDto {
                rewrite_secret: REDACTED_SECRET.to_string(),
                ..Default::default()
            }),
            ..ConfigDto::default()
        };
        assert_eq!(super::masked_field_without_stored_value(&rewrite), Some("reverse_proxy.rewrite_secret"));
        assert_eq!(super::masked_field_without_stored_value(&ConfigDto::default()), None);
    }

    #[tokio::test]
    #[allow(clippy::too_many_lines)]
    async fn config_get_masks_jwt_and_rewrite_secrets_and_save_restores_or_updates() {
        use axum::{
            body::{to_bytes, Body},
            http::Request,
        };
        use shared::{
            model::{ReverseProxyConfigDto, UserId, WebAuthConfigDto, WebUiConfigDto, REDACTED_SECRET},
            utils::HEADER_CONFIG_MAIN_REVISION,
        };
        use tower::ServiceExt;

        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("config.yml");
        let sources_file = dir.path().join("source.yml");
        let api_proxy_file = dir.path().join("api-proxy.yml");
        let backup_dir = dir.path().join("backup");
        tokio::fs::create_dir_all(&backup_dir).await.unwrap();
        tokio::fs::write(&sources_file, "inputs: []\nsources: []\n").await.unwrap();
        tokio::fs::write(&api_proxy_file, "").await.unwrap();

        let stored_jwt_secret = "0123456789abcdef0123456789abcdef";
        let stored_rewrite_secret = "00112233445566778899aabbccddeeff";
        let initial_dto = ConfigDto {
            api: shared::model::ConfigApiDto {
                host: "127.0.0.1".to_string(),
                port: 8901,
                web_root: dir.path().join("web").to_string_lossy().into_owned(),
            },
            storage_dir: Some(dir.path().to_string_lossy().into_owned()),
            backup_dir: Some(backup_dir.to_string_lossy().into_owned()),
            web_ui: Some(WebUiConfigDto {
                enabled: true,
                auth: Some(WebAuthConfigDto {
                    enabled: true,
                    issuer: "tuliprox".to_string(),
                    secret: stored_jwt_secret.to_string(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            reverse_proxy: Some(ReverseProxyConfigDto {
                rewrite_secret: stored_rewrite_secret.to_string(),
                ..Default::default()
            }),
            ..ConfigDto::default()
        };
        tokio::fs::write(&config_file, serde_saphyr::to_string(&initial_dto).unwrap()).await.unwrap();

        let app = crate::api::model::create_test_app_state(crate::model::Config::from(&initial_dto));
        let mut paths = (*app.app_config.paths.load_full()).clone();
        paths.home_path = dir.path().to_string_lossy().into_owned();
        paths.config_path.clone_from(&paths.home_path);
        paths.storage_path.clone_from(&paths.home_path);
        paths.config_file_path = config_file.to_string_lossy().into_owned();
        paths.sources_file_path = sources_file.to_string_lossy().into_owned();
        paths.api_proxy_file_path = api_proxy_file.to_string_lossy().into_owned();
        app.app_config.paths.store(Arc::new(paths));

        let web_auth = app.app_config.config.load().web_ui.as_ref().unwrap().auth.as_ref().unwrap().clone();
        let read_token = crate::auth::create_jwt_web_user(
            &web_auth,
            "viewer",
            Permission::ConfigRead.into(),
            0,
            UserId::from("web:viewer"),
        )
        .unwrap();
        let write_token = crate::auth::create_jwt_web_user(
            &web_auth,
            "admin",
            Permission::ConfigRead | Permission::ConfigWrite,
            0,
            UserId::from("web:admin"),
        )
        .unwrap();

        let router = super::v1_api_config_register_with_permissions(&app).with_state(Arc::clone(&app));

        // 1. ConfigRead response contains REDACTED_SECRET, not the raw secrets.
        let get_resp = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("GET")
                    .uri("/config")
                    .header("Authorization", format!("Bearer {read_token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK);
        let revision = get_resp.headers()[HEADER_CONFIG_MAIN_REVISION].to_str().unwrap().to_string();
        let get_bytes = to_bytes(get_resp.into_body(), usize::MAX).await.unwrap();
        let get_text = String::from_utf8(get_bytes.to_vec()).unwrap();
        assert!(!get_text.contains(stored_jwt_secret), "JWT secret leaked in response: {get_text}");
        assert!(!get_text.contains(stored_rewrite_secret), "rewrite_secret leaked in response: {get_text}");
        let shown: AppConfigDto = serde_json::from_slice(&get_bytes).unwrap();
        assert_eq!(shown.config.web_ui.as_ref().unwrap().auth.as_ref().unwrap().secret, REDACTED_SECRET);
        assert_eq!(shown.config.reverse_proxy.as_ref().unwrap().rewrite_secret, REDACTED_SECRET);

        // 2. Saving with the mask preserves the stored values on disk.
        let save_masked = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("Authorization", format!("Bearer {write_token}"))
                    .header("Content-Type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&shown.config).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(save_masked.status(), StatusCode::OK);
        let new_revision = save_masked.headers()[HEADER_CONFIG_MAIN_REVISION].to_str().unwrap().to_string();
        let persisted_after_mask = tokio::fs::read_to_string(&config_file).await.unwrap();
        assert!(persisted_after_mask.contains(stored_jwt_secret), "{persisted_after_mask}");
        assert!(persisted_after_mask.contains(stored_rewrite_secret), "{persisted_after_mask}");
        assert!(!persisted_after_mask.contains(REDACTED_SECRET), "{persisted_after_mask}");

        // 3. Saving new values stores the new values on disk.
        let new_jwt_secret = "fedcba9876543210fedcba9876543210";
        let new_rewrite_secret = "ffeeddccbbaa99887766554433221100";
        let mut updated = shown.config;
        updated.web_ui.as_mut().unwrap().auth.as_mut().unwrap().secret = new_jwt_secret.to_string();
        updated.reverse_proxy.as_mut().unwrap().rewrite_secret = new_rewrite_secret.to_string();
        let save_new = router
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("Authorization", format!("Bearer {write_token}"))
                    .header("Content-Type", "application/json")
                    .header(HEADER_IF_MATCH, new_revision)
                    .body(Body::from(serde_json::to_vec(&updated).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(save_new.status(), StatusCode::OK);
        let persisted_after_update = tokio::fs::read_to_string(&config_file).await.unwrap();
        assert!(persisted_after_update.contains(new_jwt_secret), "{persisted_after_update}");
        assert!(persisted_after_update.contains(new_rewrite_secret), "{persisted_after_update}");

        // 4. A mask typed where nothing is stored is refused and never written.
        let revision = super::read_file_revision(&config_file.to_string_lossy()).await.unwrap();
        updated.messaging = Some(shared::model::MessagingConfigDto {
            telegram: Some(shared::model::TelegramMessagingConfigDto {
                bot_token: REDACTED_SECRET.to_string(),
                chat_ids: vec!["1".to_string()],
                ..Default::default()
            }),
            ..Default::default()
        });
        let save_unknown = router
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/config/main")
                    .header("Authorization", format!("Bearer {write_token}"))
                    .header("Content-Type", "application/json")
                    .header(HEADER_IF_MATCH, revision)
                    .body(Body::from(serde_json::to_vec(&updated).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(save_unknown.status(), StatusCode::BAD_REQUEST);
        let answer = to_bytes(save_unknown.into_body(), usize::MAX).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&answer).unwrap(),
            serde_json::json!({
                "error": "a messaging secret was sent redacted without a stored value; please re-enter the secret"
            })
        );
        assert_eq!(tokio::fs::read_to_string(&config_file).await.unwrap(), persisted_after_update);
    }
}
