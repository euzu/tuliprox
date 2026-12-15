use super::{process_sources, MetadataUpdateSink, PlaylistProcessingContext};
use shared::{
    error::TuliproxError,
    model::{
        EventMessage, EventSink, LibraryScanResult, PlaylistUpdateProgressDetail, PlaylistUpdateProgressEvent,
        PlaylistUpdateState, PluginHost, SourceStats,
    },
};
use std::{future::Future, io, sync::Arc};
use tuliprox_core::model::UpdateGuard;
use tuliprox_library::library::LibraryProcessor;

/// Bulk and scheduled runs read the existing catalog. Only an explicit card request scans.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LibraryUpdateMode {
    #[default]
    ExistingCatalog,
    Rescan {
        input_id: u16,
    },
}

impl LibraryUpdateMode {
    pub(crate) fn reloads_input(self, input_id: u16) -> bool { self == Self::Rescan { input_id } }
}

/// The rebuild is not even started until the existing scanner reports complete success
/// and `before_rebuild` accepts the sources the scan used.
async fn rebuild_after_scan<T>(
    scan: impl Future<Output = io::Result<LibraryScanResult>>,
    report: impl FnOnce(LibraryScanResult),
    before_rebuild: impl FnOnce() -> io::Result<()>,
    rebuild: impl FnOnce() -> T,
) -> io::Result<T> {
    let result = scan.await?;
    let complete = result.errors == 0;
    report(result);
    if !complete {
        return Err(io::Error::other("Library rescan reported incomplete input data"));
    }
    before_rebuild()?;
    Ok(rebuild())
}

/// Whether both snapshots the scan ran with are still current. The
/// scan reads the library config, so a config reload during the scan
/// blocks the rebuild just like a sources reload does.
fn scan_snapshots_unchanged(
    scan_sources: &Arc<tuliprox_core::model::SourcesConfig>,
    scan_config: &Arc<tuliprox_core::model::Config>,
    current_sources: &Arc<tuliprox_core::model::SourcesConfig>,
    current_config: &Arc<tuliprox_core::model::Config>,
) -> bool {
    Arc::ptr_eq(scan_sources, current_sources) && Arc::ptr_eq(scan_config, current_config)
}

fn scan_still_current(
    scan_sources: &Arc<tuliprox_core::model::SourcesConfig>,
    scan_config: &Arc<tuliprox_core::model::Config>,
    app_config: &tuliprox_core::model::AppConfig,
) -> bool {
    scan_snapshots_unchanged(scan_sources, scan_config, &app_config.sources.load_full(), &app_config.config.load_full())
}

/// Captures the library settings the scan runs with together with the
/// config snapshot they came from. The final identity check retains
/// that snapshot, so both must come from one load: a reload between
/// two loads would let a scan of the old roots authorize a rebuild
/// from the new catalog.
fn capture_scan_snapshot(
    config: &arc_swap::ArcSwap<tuliprox_core::model::Config>,
) -> Result<
    (
        tuliprox_core::model::LibraryConfig,
        Option<tuliprox_core::model::MetadataUpdateConfig>,
        String,
        Arc<tuliprox_core::model::Config>,
    ),
    io::Error,
> {
    let scan_config = config.load_full();
    let library = scan_config
        .library
        .as_ref()
        .filter(|library| library.enabled)
        .ok_or_else(|| io::Error::other("Library is not enabled"))?
        .clone();
    Ok((library, scan_config.metadata_update.clone(), scan_config.storage_dir.clone(), scan_config))
}

pub(super) async fn process_manual_update<E: EventSink + Clone + 'static, M: MetadataUpdateSink, P: PluginHost>(
    ctx: &PlaylistProcessingContext<E, M, P>,
    update_guard: Option<&UpdateGuard>,
) -> (Vec<SourceStats>, Vec<TuliproxError>) {
    let LibraryUpdateMode::Rescan { input_id } = ctx.library_update_mode else {
        return process_sources(ctx).await;
    };
    let progress = |message: &str, detail| {
        ctx.events.emit(EventMessage::PlaylistUpdateProgress(
            PlaylistUpdateProgressEvent::for_run_input(
                ctx.run_id.clone(),
                ctx.execution_order,
                input_id,
                "Library rescan",
                message,
            )
            .with_detail(detail),
        ));
    };
    progress(
        "Library rescan started; selected target rebuild is waiting",
        PlaylistUpdateProgressDetail::LibraryRescanStarted,
    );
    let result = async {
        // The worker already owns the playlist permit. Never wait for a second lock:
        // a concurrent standalone scan makes this request fail, without a lock cycle.
        let _library_permit = update_guard
            .and_then(UpdateGuard::try_library)
            .ok_or_else(|| io::Error::other("Library scan is already running or its guard is unavailable"))?;
        let (library, metadata, storage_dir, scan_config) = capture_scan_snapshot(&ctx.config.config)?;
        let scan_sources = ctx.config.sources.load_full();
        let processor = LibraryProcessor::new(library, metadata.as_ref(), ctx.client.clone(), &storage_dir)
            .with_scan_inputs(&scan_sources.inputs);
        let rebuild = rebuild_after_scan(
            processor.scan_for_target_rebuild(),
            |result| {
                if result.errors > 0 {
                    log::error!("Library rescan failed for input {input_id}: incomplete scan; {result:?}");
                }
                ctx.events.emit(EventMessage::PlaylistUpdateProgress(
                    PlaylistUpdateProgressEvent::for_run_input(
                        ctx.run_id.clone(),
                        ctx.execution_order,
                        input_id,
                        "Library rescan",
                        "Library scan result",
                    )
                    .with_library_scan_result(result)
                    .with_detail(PlaylistUpdateProgressDetail::LibraryScanResult),
                ));
            },
            || {
                if scan_still_current(&scan_sources, &scan_config, &ctx.config) {
                    Ok(())
                } else {
                    Err(io::Error::other(
                        "Library config or sources changed during the rescan; selected targets were not rebuilt",
                    ))
                }
            },
            || {
                progress(
                    "Library rescan completed; loading input data and rebuilding selected targets",
                    PlaylistUpdateProgressDetail::LibraryRescanCompleted,
                );
                process_sources(ctx)
            },
        )
        .await?;
        // Retain the existing library permit until the catalog-dependent rebuild finishes.
        Ok::<_, io::Error>(rebuild.await)
    }
    .await;
    match result {
        Ok(result) => result,
        Err(error) => {
            log::error!("Library rescan failed for input {input_id}: {error}");
            if let Some(input) = ctx.config.get_input_by_id(input_id) {
                super::input_status::persist_input_completion(ctx, input.id, &input.name, PlaylistUpdateState::Failure)
                    .await;
            }
            ctx.events.emit(EventMessage::PlaylistUpdateProgress(
                PlaylistUpdateProgressEvent::input_completed(
                    ctx.run_id.clone(),
                    ctx.execution_order,
                    input_id,
                    PlaylistUpdateState::Failure,
                    "Library rescan",
                    "Library rescan failed; selected targets were not rebuilt",
                )
                .with_detail(PlaylistUpdateProgressDetail::LibraryRescanFailed),
            ));
            (Vec::new(), vec![TuliproxError::RepositoryLibrary(format!("Library rescan failed: {error}"))])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn scan_result(errors: usize) -> LibraryScanResult {
        LibraryScanResult {
            files_scanned: 0,
            groups_scanned: 0,
            files_added: 0,
            files_updated: 0,
            files_removed: 0,
            files_skipped: 0,
            errors,
        }
    }

    #[tokio::test]
    async fn manual_update_library_deferred_series_with_new_episode_blocks_target_rebuild() {
        use shared::model::{LibraryConfigDto, LibraryContentType, LibraryMetadataConfigDto, LibraryScanDirectoryDto};
        use tuliprox_core::model::LibraryConfig;
        use tuliprox_library::library::{
            DirectoryConsumption, EpisodeMetadata, MediaMetadata, MetadataCacheEntry, MetadataStorage, SeriesMetadata,
        };

        let storage_dir = tempfile::tempdir().unwrap();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let ep1 = dir_b.path().join("Show.S01E01.mkv");
        let ep2 = dir_a.path().join("Show.S01E02.mkv");
        let ep3 = dir_a.path().join("Show.S01E03.mkv");
        tokio::fs::write(&ep1, b"episode 1").await.unwrap();
        tokio::fs::write(&ep2, b"episode 2").await.unwrap();
        tokio::fs::write(&ep3, b"episode 3").await.unwrap();

        let stamp = |path: &std::path::Path| {
            let meta = std::fs::metadata(path).unwrap();
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_secs()).ok())
                .unwrap_or(0);
            (meta.len(), modified)
        };
        let seed_owner = |primary: &std::path::Path, episodes: &[(&std::path::Path, u32)]| {
            let items: Vec<EpisodeMetadata> = episodes
                .iter()
                .map(|(path, number)| {
                    let (file_size, file_modified) = stamp(path);
                    EpisodeMetadata {
                        title: format!("Episode {number}"),
                        season: 1,
                        episode: *number,
                        file_path: path.to_string_lossy().into_owned(),
                        file_size,
                        file_modified,
                        ..EpisodeMetadata::default()
                    }
                })
                .collect();
            MetadataCacheEntry::new(
                primary.to_string_lossy().into_owned(),
                0,
                0,
                MediaMetadata::Series(SeriesMetadata {
                    title: "Show".to_string(),
                    episodes: Some(items),
                    ..SeriesMetadata::default()
                }),
            )
        };

        let storage_path =
            tuliprox_library::library::resolve_metadata_storage_path(None, storage_dir.path().to_str().unwrap());
        let storage = MetadataStorage::new(storage_path);
        storage.initialize().await.unwrap();
        storage.store(&seed_owner(&ep1, &[(&ep1, 1), (&ep2, 2)])).await.unwrap();
        storage.store(&seed_owner(&ep3, &[(&ep3, 3)])).await.unwrap();

        let ep4 = dir_a.path().join("Show.S01E04.mkv");
        tokio::fs::write(&ep4, b"episode 4").await.unwrap();

        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: dir_a.path().to_string_lossy().into_owned(),
                    name: "a".to_string(),
                    content_type: LibraryContentType::Auto,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: dir_b.path().to_string_lossy().into_owned(),
                    name: "b".to_string(),
                    content_type: LibraryContentType::Auto,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: LibraryMetadataConfigDto { fallback_to_filename: true, ..LibraryMetadataConfigDto::default() },
            ..LibraryConfigDto::default()
        });
        let processor =
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage_dir.path().to_str().unwrap())
                .with_directory_consumption(vec![
                    DirectoryConsumption { video: true, music: false },
                    DirectoryConsumption::default(),
                ]);

        let rebuilt = Cell::new(false);
        let reported = std::cell::RefCell::new(None);
        let outcome = rebuild_after_scan(
            processor.scan_for_target_rebuild(),
            |scan| *reported.borrow_mut() = Some(scan),
            || Ok(()),
            || rebuilt.set(true),
        )
        .await;
        assert!(outcome.is_err(), "manual rebuild must fail when a deferred series dropped a new episode");
        assert!(!rebuilt.get(), "target rebuild must not start");
        assert_eq!(reported.borrow().as_ref().map(|r| r.errors), Some(1));
    }

    #[tokio::test]
    async fn manual_update_library_deferred_series_with_deleted_episode_blocks_target_rebuild() {
        use shared::model::{LibraryConfigDto, LibraryContentType, LibraryMetadataConfigDto, LibraryScanDirectoryDto};
        use tuliprox_core::model::LibraryConfig;
        use tuliprox_library::library::{
            DirectoryConsumption, EpisodeMetadata, MediaMetadata, MetadataCacheEntry, MetadataStorage, SeriesMetadata,
        };

        let storage_dir = tempfile::tempdir().unwrap();
        let dir_a = tempfile::tempdir().unwrap();
        let dir_b = tempfile::tempdir().unwrap();
        let ep1 = dir_a.path().join("Show.S01E01.mkv");
        let ep2 = dir_a.path().join("Show.S01E02.mkv");
        let ep3 = dir_a.path().join("Show.S01E03.mkv");
        let ep4 = dir_b.path().join("Show.S01E04.mkv");
        for episode in [&ep1, &ep2, &ep3, &ep4] {
            tokio::fs::write(episode, b"episode").await.unwrap();
        }

        let stamp = |path: &std::path::Path| {
            let meta = std::fs::metadata(path).unwrap();
            let modified = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|d| i64::try_from(d.as_secs()).ok())
                .unwrap_or(0);
            (meta.len(), modified)
        };
        let seed_owner = |primary: &std::path::Path, episodes: &[(&std::path::Path, u32)]| {
            let items: Vec<EpisodeMetadata> = episodes
                .iter()
                .map(|(path, number)| {
                    let (file_size, file_modified) = stamp(path);
                    EpisodeMetadata {
                        title: format!("Episode {number}"),
                        season: 1,
                        episode: *number,
                        file_path: path.to_string_lossy().into_owned(),
                        file_size,
                        file_modified,
                        ..EpisodeMetadata::default()
                    }
                })
                .collect();
            MetadataCacheEntry::new(
                primary.to_string_lossy().into_owned(),
                0,
                0,
                MediaMetadata::Series(SeriesMetadata {
                    title: "Show".to_string(),
                    episodes: Some(items),
                    ..SeriesMetadata::default()
                }),
            )
        };

        let storage_path =
            tuliprox_library::library::resolve_metadata_storage_path(None, storage_dir.path().to_str().unwrap());
        let storage = MetadataStorage::new(storage_path);
        storage.initialize().await.unwrap();
        storage.store(&seed_owner(&ep1, &[(&ep1, 1), (&ep2, 2)])).await.unwrap();
        storage.store(&seed_owner(&ep3, &[(&ep3, 3), (&ep4, 4)])).await.unwrap();

        // Episode 2 disappears from a consumed directory. Its owner merges
        // with a second owner that stays protected by the unconsumed
        // directory B (episode 4 also missing from discovery, but
        // unconsumed), so the group defers without any new episode.
        tokio::fs::remove_file(&ep2).await.unwrap();

        let config = LibraryConfig::from(&LibraryConfigDto {
            enabled: true,
            supported_vod_extensions: vec!["mkv".to_string()],
            supported_audio_extensions: vec!["mp3".to_string()],
            scan_directories: vec![
                LibraryScanDirectoryDto {
                    path: dir_a.path().to_string_lossy().into_owned(),
                    name: "a".to_string(),
                    content_type: LibraryContentType::Auto,
                    ..LibraryScanDirectoryDto::default()
                },
                LibraryScanDirectoryDto {
                    path: dir_b.path().to_string_lossy().into_owned(),
                    name: "b".to_string(),
                    content_type: LibraryContentType::Auto,
                    ..LibraryScanDirectoryDto::default()
                },
            ],
            metadata: LibraryMetadataConfigDto { fallback_to_filename: true, ..LibraryMetadataConfigDto::default() },
            ..LibraryConfigDto::default()
        });
        let processor =
            LibraryProcessor::new(config, None, reqwest::Client::new(), storage_dir.path().to_str().unwrap())
                .with_directory_consumption(vec![
                    DirectoryConsumption { video: true, music: false },
                    DirectoryConsumption::default(),
                ]);

        let rebuilt = Cell::new(false);
        let reported = std::cell::RefCell::new(None);
        let outcome = rebuild_after_scan(
            processor.scan_for_target_rebuild(),
            |scan| *reported.borrow_mut() = Some(scan),
            || Ok(()),
            || rebuilt.set(true),
        )
        .await;
        assert!(outcome.is_err(), "manual rebuild must fail when a deferred series lost a consumed episode");
        assert!(!rebuilt.get(), "target rebuild must not start");
        assert_eq!(reported.borrow().as_ref().map(|r| r.errors), Some(1));
    }

    #[tokio::test]
    async fn manual_update_library_rebuild_waits_for_successful_scan() {
        let completed = Cell::new(false);
        let scan = async {
            tokio::task::yield_now().await;
            completed.set(true);
            Ok(scan_result(0))
        };
        let rebuilt = rebuild_after_scan(
            scan,
            |_| {},
            || Ok(()),
            || {
                assert!(completed.get());
                "common target pipeline"
            },
        )
        .await;
        assert_eq!(rebuilt.unwrap(), "common target pipeline");
    }

    #[tokio::test]
    async fn manual_update_library_errors_and_partial_scan_never_start_target_rebuild() {
        for result in [Err(io::Error::other("scan failed")), Ok(LibraryScanResult { errors: 1, ..scan_result(0) })] {
            let rebuilt = Cell::new(false);
            let reported = std::cell::RefCell::new(None);
            let expected = result.as_ref().ok().cloned();
            assert!(rebuild_after_scan(
                async { result },
                |scan| *reported.borrow_mut() = Some(scan),
                || Ok(()),
                || rebuilt.set(true)
            )
            .await
            .is_err());
            assert_eq!(*reported.borrow(), expected);
            assert!(!rebuilt.get());
        }
    }

    #[tokio::test]
    async fn manual_update_library_sources_change_during_scan_blocks_rebuild() {
        use tuliprox_core::model::SourcesConfig;

        let sources = std::sync::Arc::new(arc_swap::ArcSwap::from_pointee(SourcesConfig::default()));
        let scan_sources = sources.load_full();
        let rebuilt = Cell::new(false);
        let reported = std::cell::RefCell::new(None);
        let outcome = rebuild_after_scan(
            async {
                sources.store(std::sync::Arc::new(SourcesConfig::default()));
                Ok(scan_result(0))
            },
            |scan| *reported.borrow_mut() = Some(scan),
            || {
                if std::sync::Arc::ptr_eq(&scan_sources, &sources.load_full()) {
                    Ok(())
                } else {
                    Err(io::Error::other("Library sources changed during the rescan"))
                }
            },
            || rebuilt.set(true),
        )
        .await;
        assert_eq!(outcome.unwrap_err().to_string(), "Library sources changed during the rescan");
        assert!(!rebuilt.get(), "target rebuild must not start on changed sources");
        assert_eq!(reported.borrow().as_ref().map(|r| r.errors), Some(0));
    }

    #[test]
    fn manual_update_library_config_change_during_scan_blocks_rebuild() {
        use tuliprox_core::model::{Config, SourcesConfig};

        let sources = std::sync::Arc::new(arc_swap::ArcSwap::from_pointee(SourcesConfig::default()));
        let configs = std::sync::Arc::new(arc_swap::ArcSwap::from_pointee(Config::default()));
        let scan_sources = sources.load_full();
        let scan_config = configs.load_full();
        assert!(scan_snapshots_unchanged(&scan_sources, &scan_config, &sources.load_full(), &configs.load_full()));

        // Only the config reloads (sources unchanged): the scan ran
        // with the old library config, so the rebuild must not start.
        configs.store(std::sync::Arc::new(Config::default()));
        assert!(
            !scan_snapshots_unchanged(&scan_sources, &scan_config, &sources.load_full(), &configs.load_full()),
            "a config reload during the scan must block the rebuild even when sources are unchanged"
        );

        // Only the sources reload: also blocks.
        let scan_config2 = configs.load_full();
        sources.store(std::sync::Arc::new(SourcesConfig::default()));
        assert!(
            !scan_snapshots_unchanged(&scan_sources, &scan_config2, &sources.load_full(), &configs.load_full()),
            "a sources reload during the scan must block the rebuild"
        );
    }

    #[test]
    fn manual_update_capture_reads_library_and_snapshot_from_one_config() {
        use shared::model::{LibraryConfigDto, LibraryScanDirectoryDto};
        use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
        use tuliprox_core::model::{Config, LibraryConfig};

        fn config_with_root(root: &str) -> Arc<Config> {
            Arc::new(Config {
                storage_dir: root.to_string(),
                library: Some(LibraryConfig::from(&LibraryConfigDto {
                    enabled: true,
                    scan_directories: vec![LibraryScanDirectoryDto {
                        path: root.to_string(),
                        name: root.to_string(),
                        ..LibraryScanDirectoryDto::default()
                    }],
                    ..LibraryConfigDto::default()
                })),
                ..Config::default()
            })
        }

        let config_a = config_with_root("root-a");
        let config_b = config_with_root("root-b");
        let swap = Arc::new(arc_swap::ArcSwap::from(config_a.clone()));
        let stop = Arc::new(AtomicBool::new(false));
        let flipper = {
            let swap = Arc::clone(&swap);
            let stop = Arc::clone(&stop);
            let (config_a, config_b) = (config_a.clone(), config_b.clone());
            std::thread::spawn(move || {
                let mut use_a = false;
                while !stop.load(AtomicOrdering::SeqCst) {
                    use_a = !use_a;
                    swap.store(Arc::clone(if use_a { &config_a } else { &config_b }));
                }
            })
        };
        let mut mismatches = 0u32;
        for _ in 0..3000 {
            let (library, _metadata, storage_dir, scan_config) = capture_scan_snapshot(&swap).expect("capture");
            let snapshot_root = scan_config.library.as_ref().and_then(|library| library.scan_directories.first());
            let matches = storage_dir == scan_config.storage_dir
                && snapshot_root.is_some_and(|dir| dir.path == library.scan_directories[0].path);
            if !matches {
                mismatches += 1;
            }
        }
        stop.store(true, AtomicOrdering::SeqCst);
        flipper.join().expect("flipper thread");
        assert_eq!(mismatches, 0, "library settings and the retained snapshot must come from one config load");
    }

    #[test]
    fn manual_update_library_bulk_reuses_catalog_without_scan_or_policy_override() {
        assert_eq!(LibraryUpdateMode::default(), LibraryUpdateMode::ExistingCatalog);
        assert!(!LibraryUpdateMode::ExistingCatalog.reloads_input(2));
        assert!(LibraryUpdateMode::Rescan { input_id: 2 }.reloads_input(2));
        assert!(!LibraryUpdateMode::Rescan { input_id: 2 }.reloads_input(3));
    }
}
