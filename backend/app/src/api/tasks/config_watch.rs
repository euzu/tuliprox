use crate::{
    api::{
        config_file::ConfigFile,
        model::{AppState, EventMessage},
    },
    model::{Config, SourcesConfig},
    utils,
    utils::is_directory,
};
use arc_swap::{access::Access, ArcSwap};
use log::{error, info, warn};
use notify::{
    event::{AccessKind, AccessMode},
    recommended_watcher, EventKind, RecursiveMode, Watcher,
};
use shared::{
    error::TuliproxError,
    model::{ConfigPaths, ConfigReloadFailure},
};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio_util::sync::CancellationToken;
use tuliprox_core::utils::FailoverSource;

#[allow(clippy::too_many_lines)]
fn start_config_watch(app_state: &Arc<AppState>, cancel_token: &CancellationToken) -> Result<(), TuliproxError> {
    // let (tx, mut rx) = mpsc::channel::<notify::Result<Event>>(100);
    let (std_tx, std_rx) = std::sync::mpsc::channel();
    let (tx, mut rx) = tokio::sync::mpsc::channel(100);

    let paths = <Arc<ArcSwap<ConfigPaths>> as Access<ConfigPaths>>::load(&app_state.app_config.paths);
    let mapping_file_path = paths.mapping_file_path.as_ref().map_or_else(String::new, ToString::to_string);
    let template_file_path = paths.template_file_path.as_ref().map_or_else(String::new, ToString::to_string);
    let failover_source = app_state.app_config.failover.load_full().source.clone();
    let files = get_watch_files(
        app_state,
        &paths,
        mapping_file_path.as_str(),
        template_file_path.as_str(),
        failover_source.as_ref(),
    );
    //
    // // Add a path to be watched. All files and directories at that path and
    // // below will be monitored for changes.
    let path = Path::new(paths.config_path.as_str());
    let working_dir = std::env::current_dir()
        .map_err(|err| TuliproxError::Io(format!("Failed to resolve config watcher directory {err}")))?;
    let settings_root = normalized_watch_path(path, &working_dir).join("user_settings");
    let recursive_mode = if (!mapping_file_path.is_empty() && utils::is_directory(&mapping_file_path))
        || (!template_file_path.is_empty() && utils::is_directory(&template_file_path))
        || failover_source.as_ref().is_some_and(FailoverSource::is_directory)
    {
        RecursiveMode::Recursive
    } else {
        RecursiveMode::NonRecursive
    };

    std::thread::spawn({
        let tx = tx.clone();
        move || {
            for res in std_rx {
                let _ = tx.blocking_send(res);
            }
            //debug!("Stopping config watch channel thread");
        }
    });

    let mut watcher = recommended_watcher(std_tx)
        .map_err(|err| TuliproxError::Io(format!("Failed to init config file watcher {err}")))?;
    watcher
        .watch(path, recursive_mode)
        .map_err(|err| TuliproxError::Io(format!("Failed to start config file watcher {err}")))?;
    info!("Watching config file changes {}", path.display());
    if let Some((extra_path, extra_mode)) =
        failover_source.as_ref().and_then(|source| extra_failover_watch(source, path, recursive_mode, &working_dir))
    {
        match watcher.watch(&extra_path, extra_mode) {
            Ok(()) => info!("Watching failover file changes {}", extra_path.display()),
            Err(err) => warn!("Failed to watch failover path {}: {err}", extra_path.display()),
        }
    }

    let event_manager = Arc::clone(&app_state.event_manager);
    let cancel = cancel_token.clone();
    let watcher_app_state = Arc::clone(app_state);

    let handle_error = move |err: TuliproxError, paths: &HashSet<PathBuf>| {
        let formatted = format_paths(paths);
        let msg = format!("Failed to reload config files [{formatted}]: {err}");
        error!("{msg}");
        // Two events, deliberately. `ServerError` is what the Web UI shows
        // as a toast; `ConfigReloadFailed` is the typed one, so an operator
        // or a plugin can subscribe to "my config stopped loading" without
        // taking every server error.
        event_manager.send_event(EventMessage::ServerError(msg.clone()));
        event_manager
            .send_event(EventMessage::ConfigReloadFailed(ConfigReloadFailure { paths: formatted, error: msg }));
    };

    tokio::spawn(async move {
        info!("Configuration file watcher started.");

        let _keep_watcher_alive = watcher;

        let mut debounce_timer = Box::pin(tokio::time::sleep(tokio::time::Duration::from_millis(0)));
        let mut timer_active = false;
        let mut pending_configs: HashMap<ConfigFile, HashSet<PathBuf>> = HashMap::new();

        loop {
            tokio::select! {
            biased;

            () = cancel.cancelled() => {
                info!("Cancellation received, shutting down watcher task.");
                break;
            }

            Some(res) = rx.recv() => {
                match res {
                    Ok(event) => {
                        // Config updates may be written atomically (temp file + rename), which
                        // doesn't always emit a Close(Write) event for the destination file.
                        // Treat rename/modify/create/remove events as reload triggers as well.
                        let is_write_event = matches!(
                            event.kind,
                            EventKind::Access(AccessKind::Close(AccessMode::Write))
                                | EventKind::Modify(_)
                                | EventKind::Create(_)
                                | EventKind::Remove(_)
                        );
                        if is_write_event {
                            let mut trigger = false;
                            for path in event.paths {
                                if is_settings_path(&path, &settings_root, &working_dir) { continue; }
                                if let Some(config_file) = resolve_watched_config_file(&path, &files) {
                                    // Consolidate updates
                                    let effective = if config_file == ConfigFile::SourceFile { ConfigFile::Sources } else { config_file };
                                    pending_configs.entry(effective).or_default().insert(path);
                                    trigger = true;
                                }
                            }

                            if trigger {
                                debounce_timer = Box::pin(tokio::time::sleep(tokio::time::Duration::from_millis(500)));
                                timer_active = true;
                            }
                        }
                    }
                    Err(e) => error!("watch error: {e:?}"),
                }
            }

            () = &mut debounce_timer, if timer_active => {
                timer_active = false;
                if !pending_configs.is_empty() {
                    for (config_file, paths) in pending_configs.drain() {
                        if skips_internal_writes(config_file)
                            && !has_external_write(&watcher_app_state.app_config.file_locks, &paths).await
                        {
                            continue;
                        }
                        let Some(path) = paths.iter().min() else { continue };
                        if let Err(err) = Box::pin(config_file.reload(path, &watcher_app_state)).await {
                           handle_error(err, &paths);
                        }
                    }
                }
            }

            else => break, // Channel closed
            }
        }
        info!("Configuration file watcher terminated.");
    });

    Ok(())
}

/// Files the server rewrites itself and records via `mark_internal_write_content`.
const fn skips_internal_writes(config_file: ConfigFile) -> bool {
    matches!(config_file, ConfigFile::Sources | ConfigFile::Template | ConfigFile::Failover)
}

/// Maps a changed path to the config file it belongs to: an exact match, or a `.yml` / `.yaml` file
/// below a watched directory (mapping, template or failover directory).
fn resolve_watched_config_file(path: &Path, files: &HashMap<PathBuf, (ConfigFile, bool)>) -> Option<ConfigFile> {
    if let Some((config_file, _is_dir)) = files.get(path) {
        return Some(*config_file);
    }
    if !path.extension().is_some_and(|ext| ext == "yml" || ext == "yaml") {
        return None;
    }
    files.iter().find(|(key, (_, is_dir))| *is_dir && path.starts_with(key)).map(|(_, (config_file, _))| *config_file)
}

/// Where an additional watch is needed so the failover files are observed, if the config directory watch does not
/// already cover them. A file needs its parent directory, a directory is watched recursively.
fn extra_failover_watch(
    source: &FailoverSource,
    config_dir: &Path,
    config_mode: RecursiveMode,
    working_dir: &Path,
) -> Option<(PathBuf, RecursiveMode)> {
    let path = source.path();
    let config_dir = normalized_watch_path(config_dir, working_dir);
    let absolute = normalized_watch_path(path, working_dir);
    if source.is_directory() {
        // The config watch is recursive whenever the failover source is a directory.
        return if absolute.starts_with(&config_dir) {
            None
        } else {
            Some((path.to_path_buf(), RecursiveMode::Recursive))
        };
    }
    let parent = absolute.parent();
    let covered = parent == Some(config_dir.as_ref())
        || (config_mode == RecursiveMode::Recursive && absolute.starts_with(&config_dir));
    if covered {
        return None;
    }
    let watch_parent = path.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    Some((watch_parent.to_path_buf(), RecursiveMode::NonRecursive))
}

async fn has_external_write(file_locks: &crate::utils::FileLockManager, paths: &HashSet<PathBuf>) -> bool {
    for path in paths {
        let _guard = file_locks.read_lock(path).await;
        if !file_locks.is_internal_write_revision(path).await {
            return true;
        }
    }
    false
}

fn format_paths(paths: &HashSet<PathBuf>) -> String {
    let mut paths = paths.iter().map(|path| path.display().to_string()).collect::<Vec<_>>();
    paths.sort_unstable();
    paths.join(", ")
}

fn get_watch_files(
    app_state: &Arc<AppState>,
    paths: &ConfigPaths,
    mapping_file_path: &str,
    template_file_path: &str,
    failover_source: Option<&FailoverSource>,
) -> HashMap<PathBuf, (ConfigFile, bool)> {
    let sources = <Arc<ArcSwap<SourcesConfig>> as Access<SourcesConfig>>::load(&app_state.app_config.sources);
    let input_files_paths = sources.get_input_files();
    let mut files = HashMap::new();
    [
        (paths.config_file_path.as_str(), ConfigFile::Config),
        (paths.api_proxy_file_path.as_str(), ConfigFile::ApiProxy),
        (mapping_file_path, ConfigFile::Mapping),
        (template_file_path, ConfigFile::Template),
        (paths.sources_file_path.as_str(), ConfigFile::Sources),
    ]
    .into_iter()
    .filter(|(path, _)| !path.is_empty())
    .for_each(|(path, config_file)| {
        files.insert(PathBuf::from(path), (config_file, is_directory(path)));
    });
    for path in input_files_paths {
        files.insert(path, (ConfigFile::SourceFile, false));
    }
    if let Some(source) = failover_source {
        files.insert(source.path().to_path_buf(), (ConfigFile::Failover, source.is_directory()));
    }
    files
}

pub fn exec_config_watch(app_state: &Arc<AppState>, cancel: &CancellationToken) {
    let hot_reload = {
        let config = <Arc<ArcSwap<Config>> as Access<Config>>::load(&app_state.app_config.config);
        config.config_hot_reload
    };

    if hot_reload {
        if let Err(err) = start_config_watch(app_state, cancel) {
            error!("Failed to start config watch: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        extra_failover_watch, format_paths, has_external_write, resolve_watched_config_file, skips_internal_writes,
    };
    use crate::{api::config_file::ConfigFile, utils::FileLockManager};
    use notify::RecursiveMode;
    use std::{
        collections::{HashMap, HashSet},
        path::{Path, PathBuf},
    };
    use tuliprox_core::utils::FailoverSource;

    fn watched_files() -> HashMap<PathBuf, (ConfigFile, bool)> {
        HashMap::from([
            (PathBuf::from("/c/config.yml"), (ConfigFile::Config, false)),
            (PathBuf::from("/c/mapping.d"), (ConfigFile::Mapping, true)),
            (PathBuf::from("/c/failover.d"), (ConfigFile::Failover, true)),
            (PathBuf::from("/c/failover.yml"), (ConfigFile::Failover, false)),
        ])
    }

    #[test]
    fn yaml_extension_in_watched_dir_resolves_config_file() {
        let files = watched_files();
        for (path, expected) in [
            ("/c/failover.d/a.yml", Some(ConfigFile::Failover)),
            ("/c/failover.d/nested/b.yaml", Some(ConfigFile::Failover)),
            ("/c/mapping.d/m.yaml", Some(ConfigFile::Mapping)),
            ("/c/failover.d/notes.txt", None),
            ("/c/failover.d/.a.yml.swp", None),
            ("/c/elsewhere/a.yaml", None),
            ("/c/config.yml", Some(ConfigFile::Config)),
            ("/c/failover.yml", Some(ConfigFile::Failover)),
        ] {
            assert_eq!(resolve_watched_config_file(Path::new(path), &files), expected, "{path}");
        }
    }

    #[test]
    fn only_server_written_files_skip_internal_writes() {
        assert!(skips_internal_writes(ConfigFile::Failover));
        assert!(skips_internal_writes(ConfigFile::Sources));
        assert!(skips_internal_writes(ConfigFile::Template));
        assert!(!skips_internal_writes(ConfigFile::Mapping));
        assert!(!skips_internal_writes(ConfigFile::Config));
    }

    #[test]
    fn failover_inside_the_config_dir_needs_no_extra_watch() {
        let work = Path::new("/w");
        let config = Path::new("/c");
        let file = FailoverSource::File(PathBuf::from("/c/failover.yml"));
        assert_eq!(extra_failover_watch(&file, config, RecursiveMode::NonRecursive, work), None);
        let dir = FailoverSource::Directory(PathBuf::from("/c/failover.d"));
        assert_eq!(extra_failover_watch(&dir, config, RecursiveMode::Recursive, work), None);
        let nested = FailoverSource::File(PathBuf::from("/c/sub/failover.yml"));
        assert_eq!(extra_failover_watch(&nested, config, RecursiveMode::Recursive, work), None);
    }

    #[test]
    fn failover_outside_the_config_dir_gets_its_own_watch() {
        let work = Path::new("/w");
        let config = Path::new("/c");
        let file = FailoverSource::File(PathBuf::from("/data/failover.yml"));
        assert_eq!(
            extra_failover_watch(&file, config, RecursiveMode::NonRecursive, work),
            Some((PathBuf::from("/data"), RecursiveMode::NonRecursive))
        );
        let dir = FailoverSource::Directory(PathBuf::from("/data/failover.d"));
        assert_eq!(
            extra_failover_watch(&dir, config, RecursiveMode::Recursive, work),
            Some((PathBuf::from("/data/failover.d"), RecursiveMode::Recursive))
        );
        // A file in a subdirectory is not seen by a non-recursive config watch.
        let nested = FailoverSource::File(PathBuf::from("/c/sub/failover.yml"));
        assert_eq!(
            extra_failover_watch(&nested, config, RecursiveMode::NonRecursive, work),
            Some((PathBuf::from("/c/sub"), RecursiveMode::NonRecursive))
        );
    }

    #[test]
    fn relative_failover_paths_are_compared_against_the_working_dir() {
        let work = Path::new("/w");
        let config = Path::new("config");
        let file = FailoverSource::File(PathBuf::from("config/failover.yml"));
        assert_eq!(extra_failover_watch(&file, config, RecursiveMode::NonRecursive, work), None);
        let bare = FailoverSource::File(PathBuf::from("failover.yml"));
        assert_eq!(
            extra_failover_watch(&bare, config, RecursiveMode::NonRecursive, work),
            Some((PathBuf::from("."), RecursiveMode::NonRecursive))
        );
    }

    #[test]
    fn pending_paths_are_formatted_completely_and_deterministically() {
        let paths = HashSet::from([PathBuf::from("z.yml"), PathBuf::from("a.yml")]);

        assert_eq!(format_paths(&paths), "a.yml, z.yml");
    }

    #[tokio::test]
    async fn external_source_event_is_not_hidden_by_internal_event() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let internal = dir.path().join("internal.csv");
        let external = dir.path().join("external.csv");
        tokio::fs::write(&internal, b"internal").await?;
        tokio::fs::write(&external, b"external").await?;
        let locks = FileLockManager::new();
        locks.mark_internal_write_content(&internal, &tokio::fs::read(&internal).await?).await;
        let paths = HashSet::from([internal, external.clone()]);

        assert!(has_external_write(&locks, &paths).await);
        locks.mark_internal_write_content(&external, &tokio::fs::read(&external).await?).await;
        assert!(!has_external_write(&locks, &paths).await);

        tokio::fs::remove_file(&external).await?;
        locks.mark_internal_removal(&external).await;
        assert!(!has_external_write(&locks, &paths).await, "the server removed the file");
        tokio::fs::write(&external, "back").await?;
        assert!(has_external_write(&locks, &paths).await, "somebody created it again");
        tokio::fs::remove_file(&external).await?;
        assert!(has_external_write(&locks, &paths).await, "and removed it");
        Ok(())
    }
}

fn normalized_watch_path<'a>(path: &'a Path, working_dir: &Path) -> Cow<'a, Path> {
    if path.is_absolute() && !path.components().any(|part| part == std::path::Component::ParentDir) {
        return Cow::Borrowed(path);
    }
    let absolute = if path.is_absolute() { Cow::Borrowed(path) } else { Cow::Owned(working_dir.join(path)) };
    let mut result = PathBuf::new();
    for component in absolute.components() {
        match component {
            std::path::Component::ParentDir => {
                result.pop();
            }
            std::path::Component::CurDir => {}
            other => result.push(other.as_os_str()),
        }
    }
    Cow::Owned(result)
}

fn is_settings_path(path: &Path, settings_root: &Path, working_dir: &Path) -> bool {
    normalized_watch_path(path, working_dir).starts_with(settings_root)
}

#[cfg(test)]
mod settings_watch_tests {
    use super::*;
    #[test]
    fn relative_and_removed_settings_paths_use_cached_directory() {
        let working_dir = Path::new("/tmp/work");
        let config = Path::new("../config/./nested/..");
        let root = normalized_watch_path(config, working_dir).join("user_settings");
        assert_eq!(root, Path::new("/tmp/config/user_settings"));
        for path in [
            "../config/user_settings/web/missing.yml",
            "../config/other/../user_settings/.tmp",
            "/tmp/config/user_settings/web/missing.yml",
        ] {
            assert!(is_settings_path(Path::new(path), &root, working_dir));
        }
        assert!(!is_settings_path(Path::new("../config/user_settings/../config.yml"), &root, working_dir));
        assert!(matches!(normalized_watch_path(Path::new("/tmp/config/config.yml"), working_dir), Cow::Borrowed(_)));
    }

    #[test]
    fn settings_subtree_is_excluded_without_excluding_neighbors() {
        let root = Path::new("/tmp/config/user_settings");
        let working_dir = Path::new("/tmp");
        assert!(is_settings_path(Path::new("/tmp/config/user_settings/web/alice.yml"), root, working_dir));
        assert!(is_settings_path(Path::new("/tmp/config/other/../user_settings/.tmp"), root, working_dir));
        assert!(!is_settings_path(Path::new("/tmp/config/user_settings_backup/config.yml"), root, working_dir));
        assert!(!is_settings_path(Path::new("/tmp/config/config.yml"), root, working_dir));
    }
}
