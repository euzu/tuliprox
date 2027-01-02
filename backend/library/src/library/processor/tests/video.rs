use super::*;

#[tokio::test]
async fn library_catalog_status_counts_canonical_episodes_and_preserves_total_items_on_reload() {
    let temp = tempfile::tempdir().unwrap();
    let config = LibraryConfig::from(&LibraryConfigDto { enabled: true, ..LibraryConfigDto::default() });
    let processor = LibraryProcessor::new(config.clone(), None, reqwest::Client::new(), temp.path().to_str().unwrap());
    let catalog_path = resolve_metadata_storage_path(None, temp.path().to_str().unwrap()).join("library");
    assert!(!catalog_path.exists(), "status must also work before the first scan");
    let empty = processor.catalog_status().await.unwrap();
    assert_eq!((empty.movies, empty.series, empty.episodes, empty.total_items), (0, 0, 0, 0));
    assert!(catalog_path.is_dir());
    for metadata in [
        MediaMetadata::Movie(super::super::super::MovieMetadata::default()),
        MediaMetadata::Series(SeriesMetadata {
            // Deliberately not the catalog's actual episode count.
            number_of_episodes: 999,
            episodes: Some(vec![EpisodeMetadata::default(); 3]),
            ..SeriesMetadata::default()
        }),
        MediaMetadata::Series(SeriesMetadata::default()),
        MediaMetadata::Music(MusicMetadata::default()),
    ] {
        // No media files exist; the status is derived exclusively from stored metadata.
        processor
            .storage
            .store(&MetadataCacheEntry::new("/not-a-real-media-file".into(), 0, 0, metadata))
            .await
            .unwrap();
    }
    let reloaded = LibraryProcessor::new(config, None, reqwest::Client::new(), temp.path().to_str().unwrap());
    let status = reloaded.catalog_status().await.unwrap();
    assert_eq!((status.movies, status.series, status.episodes, status.total_items), (1, 2, 3, 4));
    assert_eq!(status, processor.catalog_status().await.unwrap());
}

#[tokio::test]
async fn library_catalog_status_and_complete_scan_reject_corrupt_metadata() {
    let temp = tempfile::tempdir().unwrap();
    let processor = LibraryProcessor::new(
        LibraryConfig::from(&LibraryConfigDto::default()),
        None,
        reqwest::Client::new(),
        temp.path().to_str().unwrap(),
    );
    processor.storage.initialize().await.unwrap();
    let path = resolve_metadata_storage_path(None, temp.path().to_str().unwrap()).join("library/broken.json");
    tokio::fs::write(path, "not json").await.unwrap();
    assert_eq!(processor.catalog_status().await.unwrap_err().kind(), io::ErrorKind::InvalidData);
    assert_eq!(processor.scan_for_target_rebuild().await.unwrap_err().kind(), io::ErrorKind::InvalidData);
}

#[tokio::test]
async fn library_catalog_status_reports_storage_initialization_failure() {
    let temp = tempfile::tempdir().unwrap();
    let metadata_path = temp.path().join("not-a-directory");
    tokio::fs::write(&metadata_path, "occupied").await.unwrap();
    let metadata = MetadataUpdateConfig {
        cache_path: metadata_path.to_string_lossy().into_owned(),
        ..MetadataUpdateConfig::default()
    };
    let processor = LibraryProcessor::new(
        LibraryConfig::from(&LibraryConfigDto::default()),
        Some(&metadata),
        reqwest::Client::new(),
        temp.path().to_str().unwrap(),
    );

    assert!(processor.catalog_status().await.is_err(), "unreadable storage is not a zero-count catalog");
    assert_eq!(tokio::fs::read(metadata_path).await.unwrap(), b"occupied");
}

#[test]
fn test_scan_result_creation() {
    let result = LibraryScanResult {
        files_scanned: 100,
        groups_scanned: 0,
        files_added: 50,
        files_updated: 20,
        files_removed: 5,
        files_skipped: 0,
        errors: 2,
    };

    assert_eq!(result.files_scanned, 100);
    assert_eq!(result.files_added, 50);
}

#[tokio::test]
async fn local_ffprobe_enablement_falls_back_to_metadata_update_config_without_probes() {
    let mut processor = LibraryProcessor::new_with_ffprobe_availability_checker(
        LibraryConfig::from(&LibraryConfigDto::default()),
        Some(&MetadataUpdateConfig::default()),
        reqwest::Client::new(),
        "/tmp",
        Arc::new(|| Box::pin(async { false })),
    );
    processor.tool_probes = None;

    let metadata_update = MetadataUpdateConfig {
        ffprobe: tuliprox_core::model::FfprobeConfig::from(&FfprobeConfigDto {
            enabled: true,
            ..FfprobeConfigDto::default()
        }),
        ..MetadataUpdateConfig::default()
    };
    processor.metadata_update_config = Some(metadata_update);

    assert!(!processor.is_local_ffprobe_enabled().await);
}
