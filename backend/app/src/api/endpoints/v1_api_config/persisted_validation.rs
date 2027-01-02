use crate::api::model::AppState;
use shared::{
    error::TuliproxError,
    model::{ConfigDto, SourcesConfigDto},
};
use std::{path::Path, sync::Arc};

/// The existing inputs must still find every directory they select
/// in the proposed library config. Names come from the same DTO
/// conversion the loader uses, derived names included. The inputs
/// come from the persisted sources file, not the live snapshot: with
/// hot reload off the snapshot can lag the file, and only the file
/// pair must stay loadable.
pub(super) async fn validate_library_input_directories(
    app_state: &Arc<AppState>,
    cfg: &ConfigDto,
) -> Result<(), TuliproxError> {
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
pub(super) async fn confirmed_missing(path: &Path) -> bool { matches!(tokio::fs::try_exists(path).await, Ok(false)) }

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
pub(super) async fn persisted_source_inputs(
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
pub(super) async fn validate_sources_against_persisted_config(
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
pub(super) async fn persisted_library_scan_directories(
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
pub(super) async fn sync_live_scan_directories_from_persisted(
    app_state: &Arc<AppState>,
) -> Result<bool, TuliproxError> {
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
