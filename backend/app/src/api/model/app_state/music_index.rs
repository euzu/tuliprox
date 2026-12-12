use super::AppState;
use crate::library::{resolve_metadata_storage_path, MetadataStorage, MusicIndex, MusicScanDir};
use log::{debug, error, info};
use shared::model::{EventKind, EventKindMask, EventMessage, PlaylistUpdateProgressDetail};
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tokio_util::sync::CancellationToken;

impl AppState {
    /// Starts a catalog reload and index rebuild in the background.
    /// Overlapping rebuilds resolve through the holder generation.
    pub(crate) fn spawn_music_index_rebuild(self: &Arc<Self>) {
        let app_state = Arc::clone(self);
        tokio::spawn(async move {
            app_state.rebuild_music_index().await;
        });
    }

    async fn rebuild_music_index(&self) {
        let config = self.app_config.config.load_full();
        let Some(subsonic) = config.subsonic.as_ref().filter(|subsonic| subsonic.enabled) else {
            let generation = self.music_index.begin_rebuild();
            self.music_index.publish(generation, MusicIndex::empty());
            return;
        };
        let scan_dirs: Vec<MusicScanDir> = config.library.as_ref().map_or_else(Vec::new, |library| {
            library
                .scan_directories
                .iter()
                .filter(|dir| dir.enabled)
                .map(|dir| MusicScanDir { path: dir.path.clone(), content_type: dir.content_type })
                .collect()
        });
        let ignored_articles = subsonic.ignored_articles.clone();
        let storage_path = resolve_metadata_storage_path(config.metadata_update.as_ref(), &config.storage_dir);
        let storage = MetadataStorage::new(storage_path);
        if let Err(err) = storage.initialize().await {
            error!("Music index rebuild failed to open the catalog storage: {err}");
            return;
        }
        let entries = match storage.load_all_complete().await {
            Ok(entries) => entries,
            Err(err) => {
                error!("Music index rebuild failed to load the library catalog: {err}");
                return;
            }
        };
        // Take the generation after the catalog load: a failed load
        // takes none, so it cannot discard an older successful build.
        let generation = self.music_index.begin_rebuild();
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
                    () = cancel_token.cancelled() => break,
                    message = receiver.recv() => message,
                };
                match message {
                    Ok(message) => match library_rescan_action(&message) {
                        LibraryRescanAction::Started => app_state.music_index.listener_scan_started(),
                        LibraryRescanAction::Succeeded => {
                            app_state.music_index.listener_scan_finished();
                            app_state.spawn_music_index_rebuild();
                        }
                        LibraryRescanAction::Failed => app_state.music_index.listener_scan_finished(),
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
    Started,
    Succeeded,
    Failed,
    Ignore,
}

fn library_rescan_action(message: &EventMessage) -> LibraryRescanAction {
    let EventMessage::PlaylistUpdateProgress(event) = message else {
        return LibraryRescanAction::Ignore;
    };
    match event.detail {
        Some(PlaylistUpdateProgressDetail::LibraryRescanStarted) => LibraryRescanAction::Started,
        Some(PlaylistUpdateProgressDetail::LibraryRescanFailed) => LibraryRescanAction::Failed,
        // A finished scan updates the catalog even when single files failed,
        // so per-file errors never block the index rebuild.
        Some(PlaylistUpdateProgressDetail::LibraryScanResult) => LibraryRescanAction::Succeeded,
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
    async fn older_rebuild_publishes_when_newer_rebuild_fails_to_load() {
        let dir = tempfile::TempDir::new().expect("temp dir");
        let config = tuliprox_core::model::Config {
            storage_dir: dir.path().to_string_lossy().into_owned(),
            subsonic: Some(tuliprox_core::model::SubsonicConfig { enabled: true, ..Default::default() }),
            ..tuliprox_core::model::Config::default()
        };
        let state = crate::api::model::create_test_app_state(config);
        let storage_path =
            crate::library::resolve_metadata_storage_path(None, dir.path().to_str().expect("utf8 temp path"));
        let storage = crate::library::MetadataStorage::new(storage_path.clone());
        storage.initialize().await.expect("storage initializes");
        tokio::fs::write(storage_path.join("library").join("broken.json"), "not json")
            .await
            .expect("broken catalog writes");

        let older = state.music_index.begin_rebuild();
        state.rebuild_music_index().await;
        assert!(state.music_index.publish(older, crate::library::MusicIndex::empty()));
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
            LibraryRescanAction::Started
        ));
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryScanResult, Some(scan_result(0)))),
            LibraryRescanAction::Succeeded
        ));
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryScanResult, Some(scan_result(2)))),
            LibraryRescanAction::Succeeded
        ));
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryRescanFailed, None)),
            LibraryRescanAction::Failed
        ));
        assert!(matches!(
            library_rescan_action(&progress(Detail::LibraryRescanCompleted, None)),
            LibraryRescanAction::Ignore
        ));
        assert!(matches!(library_rescan_action(&EventMessage::RecordingChanged), LibraryRescanAction::Ignore));
    }
}
