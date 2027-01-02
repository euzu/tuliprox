#![allow(clippy::wildcard_imports)]
use super::{
    classification::{
        classification_fingerprint, combined_fingerprint, fingerprint_key, fingerprint_video_key,
        video_classification_fingerprint,
    },
    music::{
        cover_output_acceptable, find_cover_in_dir, find_folder_cover, find_track_lyrics_path,
        follow_symlinks_for_directory, orphan_thumbnail_sweep_needed, DirListing, MusicScanState,
        MAX_EXTRACTED_COVER_BYTES,
    },
    ownership::{allocate_scan_uuid, claim_scan_uuid, stable_scan_uuid, PathOwnerIndex, ScanUuidClaims},
    series::unique_season_count,
    *,
};
use crate::library::{
    metadata::{EpisodeMetadata, MediaMetadata, MetadataCacheEntry, MetadataSource, MusicMetadata, SeriesMetadata},
    music::{album_directory, parse_music_probe, DerivedMusicNames, MusicTags, ParsedMusicProbe},
    scanner::ScannedMediaFile,
    MediaGroup,
};
use shared::model::{
    FfprobeConfigDto, LibraryConfigDto, LibraryContentType, LibraryScanDirectoryDto, LibraryScanResult,
};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_core::model::{LibraryConfig, LibraryScanDirectory, MetadataUpdateConfig};

mod classification;
mod music_metadata;
mod music_sidecars;
mod reclassification;
mod scan;
mod series_reconcile;
mod video;

fn music_scan_processor(storage_dir: &Path, music_root: &Path) -> LibraryProcessor {
    let config = LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        scan_directories: vec![LibraryScanDirectoryDto {
            path: music_root.to_string_lossy().into_owned(),
            content_type: LibraryContentType::Music,
            ..LibraryScanDirectoryDto::default()
        }],
        ..LibraryConfigDto::default()
    });
    LibraryProcessor::new(config, None, reqwest::Client::new(), storage_dir.to_str().unwrap())
}

async fn scanned_music(storage_dir: &Path, music_root: &Path) -> Vec<crate::library::MusicMetadata> {
    let processor = music_scan_processor(storage_dir, music_root);
    processor.scan(false).await.expect("music scan");
    processor
        .get_all_entries()
        .await
        .unwrap()
        .into_iter()
        .filter_map(|entry| match entry.metadata {
            MediaMetadata::Music(music) => Some(music),
            _ => None,
        })
        .collect()
}

fn track_file(path: PathBuf, size_bytes: u64, modified_timestamp: i64) -> ScannedMediaFile {
    ScannedMediaFile {
        file_name: path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default(),
        file_path: path.to_string_lossy().into_owned(),
        path,
        extension: "mp3".to_string(),
        is_audio: true,
        size_bytes,
        modified_timestamp,
        content_type: LibraryContentType::Music,
        relative_folders: vec!["Artist".to_string(), "Album".to_string()],
        name_pattern: None,
    }
}

fn track_group(file: ScannedMediaFile) -> MediaGroup {
    MediaGroup::Track {
        file,
        artist: "Artist".to_string(),
        album_artist: None,
        album: "Album".to_string(),
        title: "Song".to_string(),
        track: None,
        disc: None,
        year: None,
    }
}

fn music_state(can_probe: bool) -> MusicScanState {
    MusicScanState {
        can_probe,
        cover_hashes: HashMap::new(),
        cover_attempts: HashMap::new(),
        folder_covers: HashMap::new(),
        folder_listings: HashMap::new(),
        ffmpeg_available: None,
        cover_extracted: false,
    }
}

fn catalog_kinds_of(entries: &[MetadataCacheEntry]) -> Vec<&'static str> {
    let mut kinds: Vec<&'static str> = entries
        .iter()
        .map(|entry| match entry.metadata {
            MediaMetadata::Movie(_) => "movie",
            MediaMetadata::Music(_) => "music",
            MediaMetadata::Series(_) => "series",
        })
        .collect();
    kinds.sort_unstable();
    kinds
}

fn extension_config(root: &Path, vod: &[&str], audio: &[&str]) -> LibraryConfig {
    LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        supported_vod_extensions: vod.iter().map(std::string::ToString::to_string).collect(),
        supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
        scan_directories: vec![LibraryScanDirectoryDto {
            path: root.to_string_lossy().into_owned(),
            name: "media".to_string(),
            content_type: LibraryContentType::Auto,
            ..LibraryScanDirectoryDto::default()
        }],
        metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
        ..LibraryConfigDto::default()
    })
}

fn typed_config(root: &Path, vod: &[&str], audio: &[&str], content_type: LibraryContentType) -> LibraryConfig {
    LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        supported_vod_extensions: vod.iter().map(std::string::ToString::to_string).collect(),
        supported_audio_extensions: audio.iter().map(std::string::ToString::to_string).collect(),
        scan_directories: vec![LibraryScanDirectoryDto {
            path: root.to_string_lossy().into_owned(),
            name: "media".to_string(),
            content_type,
            ..LibraryScanDirectoryDto::default()
        }],
        metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
        ..LibraryConfigDto::default()
    })
}

fn series_episode_paths(entry: &MetadataCacheEntry) -> Vec<String> {
    let MediaMetadata::Series(series) = &entry.metadata else {
        return Vec::new();
    };
    let mut paths: Vec<String> = series
        .episodes
        .as_ref()
        .map(|episodes| {
            episodes
                .iter()
                .filter(|episode| !episode.file_path.is_empty())
                .map(|episode| episode.file_path.clone())
                .collect()
        })
        .unwrap_or_default();
    paths.sort();
    paths
}

fn two_dir_series_processor(
    storage: &Path,
    dir_a: &Path,
    dir_b: &Path,
    consumption: Option<Vec<super::super::scanner::DirectoryConsumption>>,
) -> LibraryProcessor {
    let config = LibraryConfig::from(&LibraryConfigDto {
        enabled: true,
        supported_vod_extensions: vec!["mkv".to_string()],
        supported_audio_extensions: vec!["mp3".to_string(), "mp4".to_string()],
        scan_directories: vec![
            LibraryScanDirectoryDto {
                path: dir_a.to_string_lossy().into_owned(),
                name: "a".to_string(),
                content_type: LibraryContentType::Auto,
                ..LibraryScanDirectoryDto::default()
            },
            LibraryScanDirectoryDto {
                path: dir_b.to_string_lossy().into_owned(),
                name: "b".to_string(),
                content_type: LibraryContentType::Auto,
                ..LibraryScanDirectoryDto::default()
            },
        ],
        metadata: shared::model::LibraryMetadataConfigDto { fallback_to_filename: true, ..Default::default() },
        ..LibraryConfigDto::default()
    });
    let processor = LibraryProcessor::new(config, None, reqwest::Client::new(), storage.to_str().unwrap());
    match consumption {
        Some(plan) => processor.with_directory_consumption(plan),
        None => processor,
    }
}

fn seeded_series_owner(primary: &Path, episodes: &[(&Path, u32)]) -> MetadataCacheEntry {
    let items: Vec<EpisodeMetadata> = episodes
        .iter()
        .map(|(path, number)| {
            let (file_size, file_modified) = std::fs::metadata(path).map_or((0, 0), |meta| {
                let modified = meta
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .and_then(|duration| i64::try_from(duration.as_secs()).ok())
                    .unwrap_or(0);
                (meta.len(), modified)
            });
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
}
