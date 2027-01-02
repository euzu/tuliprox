mod classification;
mod music;
mod ownership;
mod scan;
mod series;
mod video;

#[cfg(test)]
mod tests;

use crate::library::{
    metadata::{MediaMetadata, MetadataCacheEntry},
    metadata_resolver::MetadataResolver,
    metadata_storage::MetadataStorage,
    scanner::{consumption_from_inputs, DirectoryConsumption, LibraryScanner},
    thumbnail::ThumbnailExtractor,
};
use log::warn;
use path_clean::PathClean;
use shared::model::{LibraryMetadataFormat, LibraryStatus};
use std::{fmt, future::Future, io, path::PathBuf, pin::Pin, sync::Arc};
use tuliprox_core::{
    model::{LibraryConfig, MetadataUpdateConfig},
    utils::ffmpeg::FfmpegExecutor,
};

type FfprobeAvailabilityFuture = Pin<Box<dyn Future<Output = bool> + Send>>;
type FfprobeAvailabilityChecker = Arc<dyn Fn() -> FfprobeAvailabilityFuture + Send + Sync>;

/// The two media-tool capabilities the processor needs from its host.
///
/// This replaces a `Option<Arc<AppConfig>>` field. The processor asked that
/// whole value exactly two questions - is ffprobe enabled, is ffmpeg available -
/// so it now receives those two answers instead of the application's global
/// configuration. Both are resolved once per scan, never on a hot path.
#[derive(Clone)]
pub struct MediaToolProbes {
    ffprobe_enabled: FfprobeAvailabilityChecker,
    ffmpeg_available: FfprobeAvailabilityChecker,
}

impl MediaToolProbes {
    pub fn new(ffprobe_enabled: FfprobeAvailabilityChecker, ffmpeg_available: FfprobeAvailabilityChecker) -> Self {
        Self { ffprobe_enabled, ffmpeg_available }
    }
}

impl fmt::Debug for MediaToolProbes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MediaToolProbes").finish_non_exhaustive()
    }
}

// Action taken when processing a file
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ProcessAction {
    Added,
    Updated,
    Unchanged,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum LibraryProcessError {
    #[error("{0}")]
    Resolve(String),
    #[error(transparent)]
    Io(#[from] io::Error),
}

// VOD processor that orchestrates scanning, classification, metadata resolution, and storage
pub struct LibraryProcessor {
    config: LibraryConfig,
    scanner: LibraryScanner,
    resolver: MetadataResolver,
    storage: MetadataStorage,
    thumbnail_extractor: Option<ThumbnailExtractor>,
    metadata_update_config: Option<MetadataUpdateConfig>,
    tool_probes: Option<MediaToolProbes>,
    ffprobe_availability_checker: FfprobeAvailabilityChecker,
}

pub fn resolve_metadata_storage_path(
    metadata_update_config: Option<&MetadataUpdateConfig>,
    storage_dir: &str,
) -> PathBuf {
    let configured_path = metadata_update_config.map_or_else(
        || PathBuf::from(shared::defaults::default_metadata_path()),
        |c| {
            if c.cache_path.is_empty() {
                PathBuf::from(shared::defaults::default_metadata_path())
            } else {
                PathBuf::from(c.cache_path.clone())
            }
        },
    );
    if configured_path.is_absolute() {
        configured_path.clean()
    } else {
        PathBuf::from(storage_dir).join(configured_path).clean()
    }
}

impl LibraryProcessor {
    fn default_ffprobe_availability_checker() -> FfprobeAvailabilityChecker {
        Arc::new(|| Box::pin(async { FfmpegExecutor::new().check_ffprobe_availability().await }))
    }

    /// Attaches the host's media-tool capability probes.
    ///
    /// Without them the processor falls back to its own configuration and a
    /// direct `FfmpegExecutor` check, which is what the CLI and tests use.
    #[must_use]
    pub fn with_tool_probes(mut self, probes: MediaToolProbes) -> Self {
        self.tool_probes = Some(probes);
        self
    }

    /// Scans only what the given enabled inputs consume. Without this
    /// call every directory scans for both kinds, as before.
    #[must_use]
    pub fn with_scan_inputs(self, inputs: &[Arc<tuliprox_core::model::ConfigInput>]) -> Self {
        let consumption = consumption_from_inputs(inputs, &self.config.scan_directories);
        self.with_directory_consumption(consumption)
    }

    /// Scans only the given per-directory consumption, in scan
    /// directory order.
    #[must_use]
    pub fn with_directory_consumption(mut self, consumption: Vec<DirectoryConsumption>) -> Self {
        self.scanner = LibraryScanner::new(self.config.clone()).with_consumption(consumption);
        self
    }

    // Creates a new Library processor with the given configuration
    pub fn new(
        config: LibraryConfig,
        metadata_update_config: Option<&MetadataUpdateConfig>,
        client: reqwest::Client,
        storage_dir: &str,
    ) -> Self {
        Self::new_with_ffprobe_availability_checker(
            config,
            metadata_update_config,
            client,
            storage_dir,
            Self::default_ffprobe_availability_checker(),
        )
    }

    fn new_with_ffprobe_availability_checker(
        config: LibraryConfig,
        metadata_update_config: Option<&MetadataUpdateConfig>,
        client: reqwest::Client,
        storage_dir: &str,
        ffprobe_availability_checker: FfprobeAvailabilityChecker,
    ) -> Self {
        let storage_path = resolve_metadata_storage_path(metadata_update_config, storage_dir);
        let scanner = LibraryScanner::new(config.clone());
        let storage = MetadataStorage::new(storage_path);
        let resolver =
            MetadataResolver::from_config(Some(&config), metadata_update_config, client, Some(storage.clone()));

        let thumbnail_extractor =
            if config.thumbnails.enabled { Some(ThumbnailExtractor::new(config.thumbnails.clone())) } else { None };

        Self {
            config,
            scanner,
            resolver,
            storage,
            thumbnail_extractor,
            metadata_update_config: metadata_update_config.cloned(),
            tool_probes: None,
            ffprobe_availability_checker,
        }
    }

    // Performs a full Library scan with the existing standalone best-effort behavior.

    async fn write_metadata_files(&self, entry: &MetadataCacheEntry) -> Result<(), std::io::Error> {
        // JSON is always written by storage.store()

        // TODO enrich nfo with all information, we are currently storing a subset, and rebuilding json from nfo ends in information loss!
        // Write NFO if enabled
        if self.config.metadata.formats.contains(&LibraryMetadataFormat::Nfo) {
            if let Err(e) = self.storage.write_nfo(entry).await {
                warn!("Failed to write NFO for {}: {e}", entry.file_path);
            }
        }

        Ok(())
    }

    // Gets all cached metadata entries. A failed catalog listing
    // is an error instead of an empty catalog.
    pub async fn get_all_entries(&self) -> io::Result<Vec<MetadataCacheEntry>> { self.storage.load_all().await }

    /// Current catalog counts, independent of any scan's file/group counters.
    pub async fn catalog_status(&self) -> io::Result<LibraryStatus> {
        self.storage.initialize().await?;
        let entries = self.storage.load_all_complete().await?;
        let mut status =
            LibraryStatus { enabled: self.config.enabled, total_items: entries.len(), ..LibraryStatus::default() };
        for entry in entries {
            match entry.metadata {
                MediaMetadata::Movie(_) => status.movies += 1,
                MediaMetadata::Series(series) => {
                    status.series += 1;
                    status.episodes += series.episodes.as_ref().map_or(0, Vec::len);
                }
                // Music tracks count toward total_items only.
                MediaMetadata::Music(_) => {}
            }
        }
        Ok(status)
    }
}
