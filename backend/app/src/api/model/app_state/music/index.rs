use crate::{
    api::model::app_state::AppState,
    library::{resolve_metadata_storage_path, MetadataStorage, MusicIndex, MusicScanDir},
};
use log::{debug, error, info};
use shared::model::{EventKind, EventKindMask, EventMessage, PlaylistUpdateProgressDetail, PlaylistUpdateRunId};
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

impl AppState {
    /// Starts a catalog reload and index rebuild in the background.
    /// The holder coalesces overlapping triggers into one follow-up run.
    pub(crate) fn spawn_music_index_rebuild(self: &Arc<Self>) {
        let app_state = Arc::clone(self);
        tokio::spawn(async move {
            app_state.rebuild_music_index().await;
        });
    }

    async fn rebuild_music_index(&self) {
        // Single-flight in the holder: a trigger during a running
        // rebuild marks it dirty and this loop runs one follow-up
        // rebuild after it, instead of loading the catalog in parallel.
        let Some(mut guard) = self.music_index.try_begin_rebuild() else {
            return;
        };
        loop {
            self.rebuild_music_index_once(guard.generation()).await;
            match guard.finish() {
                Some(next) => guard = next,
                None => break,
            }
        }
    }

    async fn rebuild_music_index_once(&self, generation: u64) {
        let config = self.app_config.config.load_full();
        let Some(subsonic) = config.subsonic.as_ref().filter(|subsonic| subsonic.enabled) else {
            self.music_index.publish(generation, MusicIndex::empty());
            return;
        };
        let scan_dirs: Vec<MusicScanDir> =
            config.library.as_ref().filter(|library| library.enabled).map_or_else(Vec::new, |library| {
                library
                    .scan_directories
                    .iter()
                    .filter(|dir| dir.enabled)
                    .map(|dir| MusicScanDir {
                        path: dir.path.clone(),
                        name: dir.name.clone(),
                        content_type: dir.content_type,
                        recursive: dir.recursive,
                    })
                    .collect()
            });
        if scan_dirs.is_empty() {
            self.music_index.publish(generation, MusicIndex::empty());
            return;
        }
        let ignored_articles = subsonic.ignored_articles.clone();
        let storage_path = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
        let storage = MetadataStorage::new(storage_path);
        if let Err(err) = storage.initialize().await {
            error!("Music index rebuild failed to open the catalog storage: {err}");
            return;
        }
        // Best-effort load: the index is a derived cache, so unreadable
        // entries are skipped instead of freezing the snapshot. A
        // failed listing keeps the previous index instead of
        // replacing it with an empty one.
        let entries = match storage.load_all_best_effort().await {
            Ok(entries) => entries,
            Err(err) => {
                error!("Music index rebuild failed to list the catalog storage: {err}");
                return;
            }
        };
        let built =
            tokio::task::spawn_blocking(move || MusicIndex::build(&entries, &scan_dirs, &ignored_articles)).await;
        match built {
            Ok(index) => {
                let count = index.track_count();
                if self.music_index.publish(generation, index) {
                    info!("Music index rebuilt: {count} tracks");
                } else {
                    debug!("Music index rebuild dropped: a newer rebuild superseded it");
                }
            }
            Err(err) => error!("Music index rebuild failed: {err}"),
        }
    }

    /// Follows playlist-triggered library rescans on the event bus and
    /// rebuilds the music index after a successful one. The scanning
    /// flag follows the rescan start and end details.
    pub(crate) fn spawn_music_index_rescan_listener(self: &Arc<Self>, cancel_token: &CancellationToken) {
        let mask = EventKindMask::new().with(EventKind::PlaylistUpdateProgress);
        let mut receiver = self.event_manager.subscribe_filtered(mask);
        let app_state = Arc::clone(self);
        let cancel_token = cancel_token.clone();
        tokio::spawn(async move {
            loop {
                let message = tokio::select! {
                    () = cancel_token.cancelled() => {
                        app_state.music_index.reset_listener_scans();
                        break;
                    }
                    message = receiver.recv() => message,
                };
                match message {
                    Ok(message) => match library_rescan_action(&message) {
                        LibraryRescanAction::Started(key) => {
                            app_state.music_index.listener_scan_started_key(&key);
                        }
                        LibraryRescanAction::Succeeded(key) => {
                            app_state.music_index.listener_scan_finished_key(&key);
                            app_state.spawn_music_index_rebuild();
                        }
                        LibraryRescanAction::Failed(key) => {
                            app_state.music_index.listener_scan_finished_key(&key);
                        }
                        LibraryRescanAction::Ignore => {}
                    },
                    // Missed events may hide a finished scan, so the
                    // listener share restarts from zero and a rebuild
                    // runs; the generation guard keeps the rebuild safe.
                    Err(RecvError::Lagged(_)) => {
                        app_state.music_index.reset_listener_scans();
                        app_state.spawn_music_index_rebuild();
                    }
                    Err(RecvError::Closed) => {
                        app_state.music_index.reset_listener_scans();
                        break;
                    }
                }
            }
        });
    }
}

enum LibraryRescanAction {
    Started(String),
    Succeeded(String),
    Failed(String),
    Ignore,
}

fn library_rescan_action(message: &EventMessage) -> LibraryRescanAction {
    let EventMessage::PlaylistUpdateProgress(event) = message else {
        return LibraryRescanAction::Ignore;
    };
    // The key ties terminal events to their start event, so a second
    // terminal event for one run cannot finish another run's count.
    let key = format!(
        "{}:{}",
        event.run_id.as_ref().map_or("", PlaylistUpdateRunId::as_ref),
        event.input_id.map_or_else(|| "?".to_string(), |input_id| input_id.to_string())
    );
    match event.detail {
        Some(PlaylistUpdateProgressDetail::LibraryRescanStarted) => LibraryRescanAction::Started(key),
        Some(PlaylistUpdateProgressDetail::LibraryRescanFailed) => LibraryRescanAction::Failed(key),
        // A finished scan updates the catalog even when single files failed,
        // so per-file errors never block the index rebuild.
        Some(PlaylistUpdateProgressDetail::LibraryScanResult) => LibraryRescanAction::Succeeded(key),
        _ => LibraryRescanAction::Ignore,
    }
}

#[cfg(test)]
mod tests {
    use super::{library_rescan_action, LibraryRescanAction};
    use shared::model::{
        EventMessage, LibraryScanResult, PlaylistUpdateProgressDetail, PlaylistUpdateProgressEvent,
        PlaylistUpdateRunId, PlaylistUpdateRunOrder,
    };

    fn scan_result(errors: usize) -> LibraryScanResult {
        LibraryScanResult {
            files_scanned: 1,
            groups_scanned: 1,
            files_added: 0,
            files_updated: 0,
            files_removed: 0,
            files_skipped: 0,
            errors,
        }
    }

    fn progress(detail: PlaylistUpdateProgressDetail, result: Option<LibraryScanResult>) -> EventMessage {
        let event = PlaylistUpdateProgressEvent::for_run_input(
            PlaylistUpdateRunId::from("run"),
            PlaylistUpdateRunOrder::from(1_u64),
            1,
            "Library rescan",
            "msg",
        )
        .with_detail(detail);
        let event = match result {
            Some(result) => event.with_library_scan_result(result),
            None => event,
        };
        EventMessage::PlaylistUpdateProgress(event)
    }

    #[tokio::test]
    async fn rebuild_skips_unreadable_catalog_entries() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let music_root = dir.path().join("music");
        tokio::fs::create_dir_all(&music_root).await.expect("music root creates");
        let config = tuliprox_core::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            subsonic: Some(tuliprox_core::model::SubsonicConfig { enabled: true, ..Default::default() }),
            library: Some(tuliprox_core::model::LibraryConfig {
                enabled: true,
                scan_directories: vec![tuliprox_core::model::LibraryScanDirectory {
                    enabled: true,
                    path: music_root.to_string_lossy().into_owned(),
                    content_type: shared::model::LibraryContentType::Music,
                    recursive: true,
                    ..Default::default()
                }],
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: tuliprox_core::model::LibraryMetadataConfig {
                    read_existing: tuliprox_core::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: false,
                    formats: Vec::new(),
                },
                playlist: tuliprox_core::model::LibraryPlaylistConfig {
                    movie_category: std::sync::Arc::from(""),
                    series_category: std::sync::Arc::from(""),
                    music_category: std::sync::Arc::from(""),
                },
                thumbnails: tuliprox_core::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            }),
            ..tuliprox_core::model::Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let storage = crate::library::MetadataStorage::new(storage_path.clone());
        storage.initialize().await.expect("storage initializes");
        let track_path = music_root.join("Artist").join("Album").join("01 - Song.mp3");
        let entry = crate::library::MetadataCacheEntry::new(
            track_path.to_string_lossy().into_owned(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                ..crate::library::MusicMetadata::default()
            }),
        );
        storage.store(&entry).await.expect("valid entry stores");
        tokio::fs::write(storage_path.join("library").join("broken.json"), "not json")
            .await
            .expect("broken catalog writes");

        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 1, "one broken file must not freeze the index");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rebuild_keeps_the_previous_index_when_the_catalog_directory_cannot_be_listed() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().expect("temp dir");
        let music_root = dir.path().join("music");
        tokio::fs::create_dir_all(&music_root).await.expect("music root creates");
        let config = tuliprox_core::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            subsonic: Some(tuliprox_core::model::SubsonicConfig { enabled: true, ..Default::default() }),
            library: Some(tuliprox_core::model::LibraryConfig {
                enabled: true,
                scan_directories: vec![tuliprox_core::model::LibraryScanDirectory {
                    enabled: true,
                    path: music_root.to_string_lossy().into_owned(),
                    content_type: shared::model::LibraryContentType::Music,
                    recursive: true,
                    ..Default::default()
                }],
                supported_vod_extensions: Vec::new(),
                supported_audio_extensions: Vec::new(),
                metadata: tuliprox_core::model::LibraryMetadataConfig {
                    read_existing: tuliprox_core::model::LibraryMetadataReadConfig {
                        kodi: false,
                        jellyfin: false,
                        plex: false,
                    },
                    fallback_to_filename: false,
                    formats: Vec::new(),
                },
                playlist: tuliprox_core::model::LibraryPlaylistConfig {
                    movie_category: std::sync::Arc::from(""),
                    series_category: std::sync::Arc::from(""),
                    music_category: std::sync::Arc::from(""),
                },
                thumbnails: tuliprox_core::model::ThumbnailConfig { enabled: false, width: 320, height: 180 },
            }),
            ..tuliprox_core::model::Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let storage = crate::library::MetadataStorage::new(storage_path.clone());
        storage.initialize().await.expect("storage initializes");
        let track_path = music_root.join("Artist").join("Album").join("01 - Song.mp3");
        let entry = crate::library::MetadataCacheEntry::new(
            track_path.to_string_lossy().into_owned(),
            10,
            1,
            crate::library::MediaMetadata::Music(crate::library::MusicMetadata {
                title: "Song".to_string(),
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                ..crate::library::MusicMetadata::default()
            }),
        );
        storage.store(&entry).await.expect("valid entry stores");

        state.rebuild_music_index().await;
        assert_eq!(state.music_index.track_count(), 1);

        let library_dir = storage_path.join("library");
        std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o000)).expect("block listing");
        if std::fs::read_dir(&library_dir).is_ok() {
            // Listing still works (for example as root): nothing to prove.
            std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o755)).expect("restore listing");
            return;
        }
        state.rebuild_music_index().await;
        std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o755)).expect("restore listing");
        assert_eq!(state.music_index.track_count(), 1, "a failed listing keeps the previous index");
    }

    #[tokio::test]
    async fn lagged_listener_reset_drops_scanning_without_system_job() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = tuliprox_core::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            subsonic: Some(tuliprox_core::model::SubsonicConfig { enabled: true, ..Default::default() }),
            ..tuliprox_core::model::Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        assert!(!state.music_index.is_scanning());
        state.music_index.listener_scan_started();
        assert!(state.music_index.is_scanning());
        state.music_index.reset_listener_scans();
        assert!(!state.music_index.is_scanning());
        state.music_index.listener_scan_started();
        state.music_index.scan_started();
        state.music_index.reset_listener_scans();
        assert!(state.music_index.is_scanning());
        state.music_index.scan_finished();
        assert!(!state.music_index.is_scanning());
    }

    #[test]
    fn library_rescan_details_map_to_actions() {
        use PlaylistUpdateProgressDetail as Detail;
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryRescanStarted, None)),
            LibraryRescanAction::Started(key) if key == "run:1"
        ));
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryScanResult, Some(scan_result(0)))),
            LibraryRescanAction::Succeeded(key) if key == "run:1"
        ));
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryScanResult, Some(scan_result(2)))),
            LibraryRescanAction::Succeeded(key) if key == "run:1"
        ));
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryRescanFailed, None)),
            LibraryRescanAction::Failed(key) if key == "run:1"
        ));
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryRescanCompleted, None)),
            LibraryRescanAction::Ignore
        ));
        assert!(matches!(library_rescan_action(&EventMessage::RecordingChanged), LibraryRescanAction::Ignore));
    }
}
