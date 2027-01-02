use crate::library::metadata::{MediaMetadata, MetadataCacheEntry};
use log::{debug, error, info, warn};
use path_clean::PathClean;
use std::{
    collections::{HashMap, HashSet},
    fmt::Write,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime},
};
use tokio::{fs, sync::Mutex};
use tuliprox_core::utils::atomic_json_store::{write_file_atomic, write_file_atomic_shared};

const THUMBNAILS_PATH: &str = "thumbnails";
const DEEZER_PATH: &str = "deezer";
const MUSICBRAINZ_PATH: &str = "musicbrainz";
const ARTIST_IMAGES_PATH: &str = "artist_images";
const LASTFM_PATH: &str = "lastfm";
const LIBRARY_PATH: &str = "library";
const SCAN_FINGERPRINTS_FILE: &str = "scan_fingerprints.json";
const THUMBNAIL_CLEANUP_GRACE_PERIOD: Duration = Duration::from_secs(30);

// Metadata storage for local VOD files
// Stores metadata as JSON files with UUID-based filenames
#[derive(Clone)]
pub struct MetadataStorage {
    storage_dir: PathBuf,
    mutation_guard: Arc<Mutex<()>>,
    delete_failure: Arc<std::sync::Mutex<Option<DeleteFailure>>>,
}

/// One-shot test hook state: the next delete of `uuid` fails and
/// bumps `attempts` instead of removing the row.
struct DeleteFailure {
    uuid: String,
    attempts: Arc<std::sync::atomic::AtomicUsize>,
}

impl MetadataStorage {
    /// Loads a complete canonical catalog, preserving read errors for authoritative consumers.
    pub async fn load_all_complete(&self) -> std::io::Result<Vec<MetadataCacheEntry>> {
        let mut iter = super::MetadataAsyncIter::try_new(&self.storage_dir.join(LIBRARY_PATH)).await?;
        let mut entries = Vec::new();
        while let Some(entry) = iter.try_next().await? {
            entries.push(entry);
        }
        Ok(entries)
    }

    /// Streams the catalog entries one at a time for callers that
    /// retain only a few matches, so a request never materializes
    /// the whole catalog. Unreadable entries are skipped and
    /// logged by the iterator, like in `load_all_best_effort`.
    pub async fn entries_iter(&self) -> std::io::Result<super::MetadataAsyncIter> {
        super::MetadataAsyncIter::try_new(&self.storage_dir.join(LIBRARY_PATH)).await
    }

    /// Loads the catalog for derived consumers. A failure to list
    /// the catalog directory is an error, so callers keep their
    /// previous state instead of replacing it with an empty catalog.
    /// Unreadable entries in a listed directory are skipped and
    /// logged, so one torn file cannot block the consumer.
    pub async fn load_all_best_effort(&self) -> std::io::Result<Vec<MetadataCacheEntry>> {
        let mut iter = super::MetadataAsyncIter::try_new(&self.storage_dir.join(LIBRARY_PATH)).await?;
        let mut entries = Vec::new();
        while let Some(entry) = iter.next().await {
            entries.push(entry);
        }
        Ok(entries)
    }

    /// Best-effort load that also reports whether every listed row
    /// decoded. Consumers that treat a missing row as a removed
    /// file (override pruning) must skip that reading while the
    /// flag is false: an unreadable row is unknown state, not a
    /// confirmed removal. A failed listing stays an error.
    pub async fn load_all_best_effort_with_completeness(&self) -> std::io::Result<(Vec<MetadataCacheEntry>, bool)> {
        let mut iter = super::MetadataAsyncIter::try_new(&self.storage_dir.join(LIBRARY_PATH)).await?;
        let mut entries = Vec::new();
        let mut complete = true;
        loop {
            match iter.try_next().await {
                Ok(Some(entry)) => entries.push(entry),
                Ok(None) => break,
                Err(err) => {
                    complete = false;
                    error!("Failed to read library metadata: {err}");
                }
            }
        }
        Ok((entries, complete))
    }

    // Creates a new metadata storage instance
    pub fn new(storage_dir: PathBuf) -> Self {
        Self {
            storage_dir,
            mutation_guard: Arc::new(Mutex::new(())),
            delete_failure: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// Arms a one-shot failure for the next delete of `uuid` and
    /// returns the counter the failed attempt bumps. Test seam for
    /// scans whose reconcile delete must run after the row loaded.
    #[cfg(test)]
    pub(crate) fn fail_next_delete(&self, uuid: &str) -> Arc<std::sync::atomic::AtomicUsize> {
        let attempts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut slot = self.delete_failure.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(DeleteFailure { uuid: uuid.to_string(), attempts: Arc::clone(&attempts) });
        attempts
    }

    fn take_delete_failure(&self, uuid: &str) -> Option<Arc<std::sync::atomic::AtomicUsize>> {
        let mut slot = self.delete_failure.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        match slot.as_ref() {
            Some(failure) if failure.uuid == uuid => slot.take().map(|failure| failure.attempts),
            _ => None,
        }
    }

    // Initializes the storage directory
    pub async fn initialize(&self) -> std::io::Result<()> {
        if !fs::try_exists(&self.storage_dir).await.unwrap_or(false) {
            info!("Creating metadata storage directory: {}", self.storage_dir.display());
        }
        fs::create_dir_all(&self.storage_dir).await?;
        fs::create_dir_all(self.storage_dir.join(LIBRARY_PATH)).await?;
        fs::create_dir_all(self.storage_dir.join(THUMBNAILS_PATH)).await?;
        // The deezer directory is optional artwork storage: the artwork
        // job creates it when it runs, so a stray file there cannot
        // abort every library scan.
        Ok(())
    }

    // Stores metadata for a video file
    pub async fn store(&self, entry: &MetadataCacheEntry) -> std::io::Result<()> {
        let _guard = self.mutation_guard.lock().await;
        let file_path = self.get_library_metadata_file_path(&entry.uuid);

        debug!("Storing metadata for {}: {}", entry.file_path, file_path.clean().display());

        let json =
            serde_json::to_string_pretty(entry).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        // The atomic helper writes a temp file and renames it over the
        // target, so readers never see a torn entry.
        write_file_atomic(&file_path, json.as_bytes()).await?;

        Ok(())
    }

    // Loads metadata for a specific UUID
    pub async fn load_by_uuid(&self, uuid: &str) -> Option<MetadataCacheEntry> {
        let file_path = self.get_library_metadata_file_path(uuid);

        if !fs::try_exists(&file_path).await.unwrap_or(false) {
            return None;
        }

        match fs::read_to_string(&file_path).await {
            Ok(content) => match serde_json::from_str::<MetadataCacheEntry>(&content) {
                Ok(entry) => Some(entry),
                Err(e) => {
                    error!("Failed to parse metadata file {}: {}", file_path.display(), e);
                    None
                }
            },
            Err(e) => {
                error!("Failed to read metadata file {}: {}", file_path.display(), e);
                None
            }
        }
    }

    // Loads all metadata entries from storage. A missing library
    // directory loads as an empty catalog; any other listing failure
    // is an error, so callers keep their state instead of treating
    // the catalog as empty. Unreadable entry files are logged and
    // skipped.
    pub async fn load_all(&self) -> std::io::Result<Vec<MetadataCacheEntry>> {
        let mut entries = Vec::new();
        let library_dir = self.storage_dir.join(LIBRARY_PATH);

        let mut read_dir = match fs::read_dir(&library_dir).await {
            Ok(dir) => dir,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(entries),
            Err(e) => return Err(e),
        };

        while let Some(dir_entry) = read_dir.next_entry().await? {
            let path = dir_entry.path();
            if path.extension().and_then(|s| s.to_str()) == Some("json") {
                match fs::read_to_string(&path).await {
                    Ok(content) => match serde_json::from_str::<MetadataCacheEntry>(&content) {
                        Ok(entry) => entries.push(entry),
                        Err(e) => {
                            error!("Failed to parse metadata file {}: {}", path.display(), e);
                        }
                    },
                    Err(e) => {
                        error!("Failed to read metadata file {}: {}", path.display(), e);
                    }
                }
            }
        }

        debug!("Loaded {} metadata entries from storage", entries.len());
        Ok(entries)
    }

    // Deletes metadata for a specific UUID
    pub async fn delete_by_uuid(&self, uuid: &str) -> std::io::Result<()> {
        if let Some(attempts) = self.take_delete_failure(uuid) {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            return Err(std::io::Error::other("injected delete failure"));
        }
        let _guard = self.mutation_guard.lock().await;
        let entry = self.load_by_uuid(uuid).await;
        let file_path = self.get_library_metadata_file_path(uuid);

        // Attempt the removal instead of probing first: a missing
        // file is a success, every other failure propagates so the
        // caller can count a scan error and keep its fingerprint.
        match fs::remove_file(&file_path).await {
            Ok(()) => debug!("Deleting metadata file: {}", file_path.display()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }

        // The unlink above is the delete. The reference listing
        // only decides which thumbnails leave with the row: a row
        // without references needs no listing, and a listing that
        // fails keeps the thumbnails instead of failing the delete.
        // The complete load keeps an unreadable remaining row from
        // losing a thumbnail it still references.
        if let Some(entry) = entry {
            let thumbnail_ids = referenced_thumbnail_ids_for_entry(&entry);
            if !thumbnail_ids.is_empty() {
                match self.load_all_complete().await {
                    Ok(cached_entries) => {
                        for thumbnail_id in &thumbnail_ids {
                            self.delete_unreferenced_thumbnail(thumbnail_id.as_str(), Some(&cached_entries)).await;
                        }
                    }
                    Err(err) => {
                        warn!(
                            "Failed to load catalog entries after deleting {}: {err}; keeping its thumbnails",
                            entry.file_path
                        );
                    }
                }
            }
        }

        Ok(())
    }

    async fn delete_unreferenced_thumbnail(&self, hash: &str, cached_entries: Option<&[MetadataCacheEntry]>) {
        let loaded_entries;
        let entries = if let Some(entries) = cached_entries {
            entries
        } else {
            match self.load_all_complete().await {
                Ok(entries) => {
                    loaded_entries = entries;
                    &loaded_entries
                }
                Err(err) => {
                    warn!("Failed to load catalog entries before deleting thumbnail {hash}: {err}; keeping it");
                    return;
                }
            }
        };

        let still_referenced = entries.iter().any(|entry| entry_references_thumbnail(entry, hash));
        if still_referenced {
            return;
        }

        let path = self.get_thumbnail_path(hash);
        if fs::try_exists(&path).await.unwrap_or(false) {
            debug!("Deleting thumbnail file: {}", path.display());
            if let Err(err) = fs::remove_file(&path).await {
                warn!("Failed to delete thumbnail {}: {err}", path.display());
            }
        }
    }

    // Cleans up metadata for files that no longer exist
    pub async fn cleanup_orphaned(&self) -> std::io::Result<usize> {
        let _guard = self.mutation_guard.lock().await;
        // A row that cannot be read keeps its thumbnails: the
        // complete load reports it instead of skipping it. Only a
        // missing catalog directory reads as no entries; a failed
        // read of a row inside a directory that opened propagates.
        let library_dir = self.storage_dir.join(LIBRARY_PATH);
        match fs::try_exists(&library_dir).await {
            Ok(true) => {}
            Ok(false) => return Ok(0),
            Err(err) => return Err(err),
        }
        let entries = self.load_all_complete().await?;

        // Partition into orphaned (source file missing) and surviving entries in a
        // single pass so we read the library exactly once for the whole cleanup.
        let mut orphaned = Vec::new();
        let mut surviving = Vec::new();
        for entry in entries {
            if fs::try_exists(&entry.file_path).await.unwrap_or(false) {
                surviving.push(entry);
            } else {
                orphaned.push(entry);
            }
        }

        if orphaned.is_empty() {
            return Ok(0);
        }

        // Thumbnails referenced by any surviving entry must be kept. Compute the
        // set once instead of reloading the library for every orphaned entry.
        let mut surviving_thumbnails: HashSet<String> =
            surviving.iter().flat_map(referenced_thumbnail_ids_for_entry).collect();

        let mut deleted_count = 0;
        let mut candidate_thumbnails: HashSet<String> = HashSet::new();
        for entry in &orphaned {
            info!("Removing orphaned metadata for missing file: {}", entry.file_path);
            let file_path = self.get_library_metadata_file_path(&entry.uuid);
            match fs::remove_file(&file_path).await {
                Ok(()) => deleted_count += 1,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    error!("Failed to delete orphaned metadata: {e}");
                    surviving_thumbnails.extend(referenced_thumbnail_ids_for_entry(entry));
                    continue;
                }
            }
            for thumbnail_id in referenced_thumbnail_ids_for_entry(entry) {
                candidate_thumbnails.insert(thumbnail_id);
            }
        }

        // Delete thumbnails that the removed entries referenced and that no
        // surviving entry still references.
        for thumbnail_id in candidate_thumbnails {
            if surviving_thumbnails.contains(&thumbnail_id) {
                continue;
            }
            let path = self.get_thumbnail_path(&thumbnail_id);
            if fs::try_exists(&path).await.unwrap_or(false) {
                debug!("Deleting thumbnail file: {}", path.display());
                if let Err(err) = fs::remove_file(&path).await {
                    warn!("Failed to delete thumbnail {}: {err}", path.display());
                }
            }
        }

        if deleted_count > 0 {
            info!("Cleaned up {deleted_count} orphaned metadata entries");
        }

        Ok(deleted_count)
    }

    // Builds a map of file paths to UUIDs for quick lookups
    pub async fn build_path_index(&self) -> std::io::Result<HashMap<String, String>> {
        let entries = self.load_all().await?;
        Ok(entries.into_iter().map(|entry| (entry.file_path.clone(), entry.uuid.clone())).collect())
    }

    /// Loads the per-root classification fingerprints of the last
    /// completed scan, keyed by scan directory path. A missing or
    /// unreadable file reads as no fingerprints stored yet.
    pub async fn load_scan_fingerprints(&self) -> HashMap<String, String> {
        let file_path = self.storage_dir.join(SCAN_FINGERPRINTS_FILE);
        match fs::read_to_string(&file_path).await {
            Ok(content) => match serde_json::from_str::<HashMap<String, String>>(&content) {
                Ok(fingerprints) => fingerprints,
                Err(err) => {
                    warn!("Failed to parse scan fingerprints {}: {err}; treating as first scan", file_path.display());
                    HashMap::new()
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(err) => {
                warn!("Failed to read scan fingerprints {}: {err}; treating as first scan", file_path.display());
                HashMap::new()
            }
        }
    }

    /// Stores the per-root classification fingerprints atomically.
    pub async fn store_scan_fingerprints(&self, fingerprints: &HashMap<String, String>) -> std::io::Result<()> {
        let file_path = self.storage_dir.join(SCAN_FINGERPRINTS_FILE);
        let json = serde_json::to_string_pretty(fingerprints)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_file_atomic(&file_path, json.as_bytes()).await
    }

    // Gets the metadata file path for a Local library
    fn get_library_metadata_file_path(&self, uuid: &str) -> PathBuf {
        self.storage_dir.join(LIBRARY_PATH).join(format!("{uuid}.json"))
    }

    pub fn get_thumbnail_path(&self, hash: &str) -> PathBuf {
        self.storage_dir.join(THUMBNAILS_PATH).join(format!("{hash}.jpg"))
    }

    /// Directory of the scaled cover art cache below the library data.
    pub fn covers_dir(&self) -> PathBuf { self.storage_dir.join(LIBRARY_PATH).join("covers") }

    /// Directory holding Deezer artwork files and its cache.
    pub fn deezer_dir(&self) -> PathBuf { self.storage_dir.join(DEEZER_PATH) }

    /// Directory holding `MusicBrainz` album facts and their covers.
    pub fn musicbrainz_dir(&self) -> PathBuf { self.storage_dir.join(MUSICBRAINZ_PATH) }

    /// Directory holding artist image records and their files.
    pub fn artist_images_dir(&self) -> PathBuf { self.storage_dir.join(ARTIST_IMAGES_PATH) }

    /// Directory holding Last.fm artist info records.
    pub fn lastfm_dir(&self) -> PathBuf { self.storage_dir.join(LASTFM_PATH) }

    /// Path of one admin-uploaded custom cover file. Only the file
    /// name component is used.
    pub fn override_cover_path(&self, file_name: &str) -> PathBuf {
        crate::library::music_override_cover_path(&self.storage_dir, file_name)
    }

    /// Path of one Deezer image file by stored file name. Only
    /// the file name component is used.
    pub fn deezer_file_path(&self, file_name: &str) -> PathBuf {
        let name =
            PathBuf::from(file_name).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        self.deezer_dir().join(name)
    }

    pub async fn store_thumbnail(&self, hash: &str, data: &[u8]) -> std::io::Result<()> {
        let _guard = self.mutation_guard.lock().await;
        let path = self.get_thumbnail_path(hash);
        write_file_atomic(&path, data).await?;
        debug!("Stored thumbnail: {}", path.display());
        Ok(())
    }

    pub async fn has_thumbnail(&self, hash: &str) -> bool {
        fs::try_exists(self.get_thumbnail_path(hash)).await.unwrap_or(false)
    }

    /// Removes thumbnail files that are not referenced by any metadata entry.
    pub async fn cleanup_orphaned_thumbnails(&self) {
        let _guard = self.mutation_guard.lock().await;
        let thumb_dir = self.storage_dir.join(THUMBNAILS_PATH);
        if !fs::try_exists(&thumb_dir).await.unwrap_or(false) {
            return;
        }

        // Collect all referenced hashes. A failed load keeps every
        // thumbnail instead of sweeping against an empty reference set.
        let entries = match self.load_all_complete().await {
            Ok(entries) => entries,
            Err(err) => {
                error!("Failed to load catalog entries before the thumbnail sweep: {err}");
                return;
            }
        };
        let referenced: std::collections::HashSet<String> =
            entries.iter().flat_map(referenced_thumbnail_ids_for_entry).collect();

        // Walk thumbnail dir and delete unreferenced files
        let Ok(mut dir) = fs::read_dir(&thumb_dir).await else { return };
        while let Ok(Some(entry)) = dir.next_entry().await {
            let path = entry.path();
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if !referenced.contains(stem) && !is_recent_thumbnail(&path).await {
                    debug!("Removing orphaned thumbnail: {}", path.display());
                    if let Err(err) = fs::remove_file(&path).await {
                        warn!("Failed to remove orphaned thumbnail {}: {err}", path.display());
                    }
                }
            }
        }
    }

    fn get_tmdb_movie_data_file_path(&self, tmdb_id: u32) -> PathBuf {
        self.storage_dir.join("movie").join(format!("movie_{tmdb_id}.tmdb"))
    }

    fn get_tmdb_series_data_file_path(&self, tmdb_id: u32) -> PathBuf {
        self.storage_dir.join("series").join(format!("series_{tmdb_id}.tmdb"))
    }

    // write raw tmdb movie info
    pub async fn store_tmdb_movie_info(&self, movie_id: u32, content: &[u8]) -> std::io::Result<PathBuf> {
        let file_path = self.get_tmdb_movie_data_file_path(movie_id);
        debug!("Storing raw tmdb movie metadata for {}", file_path.clean().display());
        self.store_file(content, file_path).await
    }

    pub async fn read_tmdb_movie_info(&self, movie_id: u32) -> std::io::Result<Vec<u8>> {
        fs::read(self.get_tmdb_movie_data_file_path(movie_id)).await
    }

    // write raw tmdb series info
    pub async fn store_tmdb_series_info(&self, series_id: u32, content: &[u8]) -> std::io::Result<PathBuf> {
        let file_path = self.get_tmdb_series_data_file_path(series_id);
        debug!("Storing raw tmdb series metadata for {}", file_path.clean().display());
        self.store_file(content, file_path).await
    }

    pub async fn read_tmdb_series_info(&self, series_id: u32) -> std::io::Result<Vec<u8>> {
        fs::read(self.get_tmdb_series_data_file_path(series_id)).await
    }

    async fn store_file(&self, content: &[u8], file_path: PathBuf) -> std::io::Result<PathBuf> {
        write_file_atomic(&file_path, content).await?;
        Ok(file_path)
    }

    // Writes an NFO file for the given metadata
    pub async fn write_nfo(&self, entry: &MetadataCacheEntry) -> std::io::Result<()> {
        let nfo_content = Self::generate_nfo_content(&entry.metadata);
        let nfo_path = PathBuf::from(entry.file_path.clone()).with_extension("nfo");

        if !fs::try_exists(&nfo_path).await.unwrap_or(false) {
            debug!("Writing NFO file: {}", nfo_path.display());
            // Media servers under another account read the sidecar.
            write_file_atomic_shared(&nfo_path, nfo_content.as_bytes()).await?;
        }

        Ok(())
    }

    // Generates NFO XML content from metadata
    fn generate_nfo_content(metadata: &MediaMetadata) -> String {
        match metadata {
            MediaMetadata::Movie(movie) => {
                let mut nfo = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<movie>\n");
                let _ = writeln!(nfo, "  <title>{}</title>", Self::xml_escape(&movie.title));

                if let Some(ref original_title) = movie.original_title {
                    let _ = writeln!(nfo, "  <originaltitle>{}</originaltitle>", Self::xml_escape(original_title));
                }

                if let Some(year) = movie.year {
                    let _ = writeln!(nfo, "  <year>{year}</year>");
                }

                if let Some(ref plot) = movie.plot {
                    let _ = writeln!(nfo, "  <plot>{}</plot>", Self::xml_escape(plot));
                }

                if let Some(ref tagline) = movie.tagline {
                    let _ = writeln!(nfo, "  <tagline>{}</tagline>", Self::xml_escape(tagline));
                }

                if let Some(runtime) = movie.runtime {
                    let _ = writeln!(nfo, "  <runtime>{runtime}</runtime>");
                }

                if let Some(ref imdb_id) = movie.imdb_id {
                    let _ = writeln!(nfo, "  <imdbid>{}</imdbid>", Self::xml_escape(imdb_id));
                }

                if let Some(tmdb_id) = movie.tmdb_id {
                    let _ = writeln!(nfo, "  <tmdbid>{tmdb_id}</tmdbid>");
                }

                if let Some(rating) = movie.rating {
                    let _ = writeln!(nfo, "  <rating>{rating}</rating>");
                }

                if let Some(genres) = movie.genres.as_ref() {
                    for genre in genres {
                        let _ = writeln!(nfo, "  <genre>{}</genre>", Self::xml_escape(genre));
                    }
                }

                if let Some(directors) = movie.directors.as_ref() {
                    for director in directors {
                        let _ = writeln!(nfo, "  <director>{}</director>", Self::xml_escape(director));
                    }
                }

                if let Some(ref poster) = movie.poster {
                    let _ = writeln!(nfo, "  <thumb>{}</thumb>", Self::xml_escape(poster));
                }

                nfo.push_str("</movie>\n");
                nfo
            }
            MediaMetadata::Series(series) => {
                let mut nfo = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<tvshow>\n");
                let _ = writeln!(nfo, "  <title>{}</title>", Self::xml_escape(&series.title));

                if let Some(year) = series.year {
                    let _ = writeln!(nfo, "  <year>{year}</year>");
                }

                if let Some(ref plot) = series.plot {
                    let _ = writeln!(nfo, "  <plot>{}</plot>", Self::xml_escape(plot));
                }

                if let Some(ref imdb_id) = series.imdb_id {
                    let _ = writeln!(nfo, "  <imdbid>{}</imdbid>", Self::xml_escape(imdb_id));
                }

                if let Some(tmdb_id) = series.tmdb_id {
                    let _ = writeln!(nfo, "  <tmdbid>{tmdb_id}</tmdbid>");
                }

                if let Some(tvdb_id) = series.tvdb_id {
                    let _ = writeln!(nfo, "  <tvdbid>{tvdb_id}</tvdbid>");
                }

                if let Some(genres) = series.genres.as_ref() {
                    for genre in genres {
                        let _ = writeln!(nfo, "  <genre>{}</genre>", Self::xml_escape(genre));
                    }
                }

                if let Some(ref status) = series.status {
                    let _ = writeln!(nfo, "  <status>{}</status>", Self::xml_escape(status));
                }

                nfo.push_str("</tvshow>\n");
                nfo
            }
            MediaMetadata::Music(music) => {
                let mut nfo = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\" standalone=\"yes\"?>\n<music>\n");
                let _ = writeln!(nfo, "  <title>{}</title>", Self::xml_escape(&music.title));
                let _ = writeln!(nfo, "  <artist>{}</artist>", Self::xml_escape(&music.artist));
                let _ = writeln!(nfo, "  <album>{}</album>", Self::xml_escape(&music.album));

                if let Some(year) = music.year {
                    let _ = writeln!(nfo, "  <year>{year}</year>");
                }
                if let Some(track) = music.track {
                    let _ = writeln!(nfo, "  <track>{track}</track>");
                }
                if let Some(genre) = &music.genre {
                    let _ = writeln!(nfo, "  <genre>{}</genre>", Self::xml_escape(genre));
                }

                nfo.push_str("</music>\n");
                nfo
            }
        }
    }

    // Escapes XML special characters
    fn xml_escape(s: &str) -> String {
        s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&apos;")
    }
}

async fn is_recent_thumbnail(path: &std::path::Path) -> bool {
    let Ok(metadata) = fs::metadata(path).await else {
        return false;
    };

    let reference_time = metadata.modified().or_else(|_| metadata.created());
    let Ok(reference_time) = reference_time else {
        return false;
    };

    SystemTime::now().duration_since(reference_time).is_ok_and(|age| age < THUMBNAIL_CLEANUP_GRACE_PERIOD)
}

fn referenced_thumbnail_ids_for_entry(entry: &MetadataCacheEntry) -> Vec<String> {
    let mut ids = Vec::new();
    if let Some(hash) = entry.thumbnail_hash.as_ref() {
        ids.push(hash.clone());
    }
    if let MediaMetadata::Series(series) = &entry.metadata {
        if let Some(episodes) = series.episodes.as_ref() {
            ids.extend(episodes.iter().filter_map(|episode| episode.thumbnail_id.clone()));
        }
    }
    ids
}

fn entry_references_thumbnail(entry: &MetadataCacheEntry, hash: &str) -> bool {
    entry.thumbnail_hash.as_deref() == Some(hash)
        || match &entry.metadata {
            MediaMetadata::Movie(_) | MediaMetadata::Music(_) => false,
            MediaMetadata::Series(series) => series
                .episodes
                .as_ref()
                .is_some_and(|episodes| episodes.iter().any(|episode| episode.thumbnail_id.as_deref() == Some(hash))),
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::metadata::{MetadataSource, MovieMetadata};
    use filetime::{set_file_mtime, FileTime};
    use std::time::{Duration, SystemTime};

    #[tokio::test]
    async fn test_store_and_load() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(temp_dir.path().to_path_buf());
        storage.initialize().await.unwrap();

        let entry = MetadataCacheEntry::new(
            "/test/movie.mp4".to_string(),
            1024,
            1_234_567_890,
            MediaMetadata::Movie(MovieMetadata {
                title: "Test Movie".to_string(),
                year: Some(2020),
                plot: Some("Test Movie plot".to_string()),
                rating: Some(7.23f64),
                source: MetadataSource::FilenameParsed,
                ..MovieMetadata::default()
            }),
        );

        // Store
        storage.store(&entry).await.unwrap();

        // Load by UUID
        let loaded = storage.load_by_uuid(&entry.uuid).await;
        assert!(loaded.is_some());
        assert_eq!(loaded.unwrap().file_path, entry.file_path);

        // Delete
        storage.delete_by_uuid(&entry.uuid).await.unwrap();
        let deleted = storage.load_by_uuid(&entry.uuid).await;
        assert!(deleted.is_none());
    }

    #[tokio::test]
    async fn test_thumbnail_storage_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(dir.path().to_path_buf());
        storage.initialize().await.unwrap();

        let hash = "abc123def456";
        let data = b"fake jpeg data";

        assert!(!storage.has_thumbnail(hash).await);
        storage.store_thumbnail(hash, data).await.unwrap();
        assert!(storage.has_thumbnail(hash).await);

        let path = storage.get_thumbnail_path(hash);
        assert!(path.exists());
        let read_back = tokio::fs::read(&path).await.unwrap();
        assert_eq!(read_back, data);
    }

    #[tokio::test]
    async fn test_delete_by_uuid_removes_unreferenced_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(dir.path().to_path_buf());
        storage.initialize().await.unwrap();

        let mut entry = MetadataCacheEntry::new(
            "/test/movie.mp4".to_string(),
            1024,
            1_234_567_890,
            MediaMetadata::Movie(MovieMetadata::default()),
        );
        entry.thumbnail_hash = Some("thumb-delete-me".to_string());
        storage.store(&entry).await.unwrap();
        storage.store_thumbnail("thumb-delete-me", b"jpeg").await.unwrap();

        storage.delete_by_uuid(&entry.uuid).await.unwrap();

        assert!(!storage.has_thumbnail("thumb-delete-me").await);
    }

    #[tokio::test]
    async fn test_delete_by_uuid_keeps_shared_thumbnail() {
        let dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(dir.path().to_path_buf());
        storage.initialize().await.unwrap();

        let mut entry_a =
            MetadataCacheEntry::new("/test/a.mp4".to_string(), 100, 1, MediaMetadata::Movie(MovieMetadata::default()));
        entry_a.thumbnail_hash = Some("shared-thumb".to_string());

        let mut entry_b =
            MetadataCacheEntry::new("/test/b.mp4".to_string(), 200, 2, MediaMetadata::Movie(MovieMetadata::default()));
        entry_b.thumbnail_hash = Some("shared-thumb".to_string());

        storage.store(&entry_a).await.unwrap();
        storage.store(&entry_b).await.unwrap();
        storage.store_thumbnail("shared-thumb", b"jpeg").await.unwrap();

        storage.delete_by_uuid(&entry_a.uuid).await.unwrap();

        assert!(storage.has_thumbnail("shared-thumb").await);
    }

    #[tokio::test]
    async fn test_delete_by_uuid_keeps_thumbnail_when_remaining_row_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(dir.path().to_path_buf());
        storage.initialize().await.unwrap();

        let mut entry_a =
            MetadataCacheEntry::new("/test/a.mp4".to_string(), 100, 1, MediaMetadata::Movie(MovieMetadata::default()));
        entry_a.thumbnail_hash = Some("shared-thumb".to_string());
        let mut entry_b =
            MetadataCacheEntry::new("/test/b.mp4".to_string(), 200, 2, MediaMetadata::Movie(MovieMetadata::default()));
        entry_b.thumbnail_hash = Some("shared-thumb".to_string());
        storage.store(&entry_a).await.unwrap();
        storage.store(&entry_b).await.unwrap();
        storage.store_thumbnail("shared-thumb", b"jpeg").await.unwrap();

        // The remaining row still references the thumbnail but can
        // no longer be read: the delete keeps the thumbnail and
        // still reports success for the completed unlink.
        let broken_path = storage.get_library_metadata_file_path(&entry_b.uuid);
        tokio::fs::write(&broken_path, "not json").await.unwrap();

        let result = storage.delete_by_uuid(&entry_a.uuid).await;
        assert!(result.is_ok(), "the unlink reports success: {result:?}");
        assert!(storage.load_by_uuid(&entry_a.uuid).await.is_none());
        assert!(storage.has_thumbnail("shared-thumb").await, "an unreadable remaining row keeps its thumbnail");
    }

    #[tokio::test]
    async fn test_cleanup_orphaned_thumbnails_keeps_recent_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(dir.path().to_path_buf());
        storage.initialize().await.unwrap();

        storage.store_thumbnail("fresh-orphan", b"jpeg").await.unwrap();

        storage.cleanup_orphaned_thumbnails().await;

        assert!(storage.has_thumbnail("fresh-orphan").await);
    }

    #[tokio::test]
    async fn test_cleanup_orphaned_thumbnails_removes_stale_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(dir.path().to_path_buf());
        storage.initialize().await.unwrap();

        storage.store_thumbnail("stale-orphan", b"jpeg").await.unwrap();
        let thumbnail_path = storage.get_thumbnail_path("stale-orphan");
        let stale_time = FileTime::from_system_time(SystemTime::now() - Duration::from_mins(1));
        set_file_mtime(&thumbnail_path, stale_time).unwrap();

        storage.cleanup_orphaned_thumbnails().await;

        assert!(!storage.has_thumbnail("stale-orphan").await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_store_replaces_file_atomically() {
        use std::os::unix::fs::MetadataExt;
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(temp_dir.path().to_path_buf());
        storage.initialize().await.unwrap();
        let mut entry = MetadataCacheEntry::new(
            "/test/movie.mp4".to_string(),
            1024,
            1,
            MediaMetadata::Movie(MovieMetadata::default()),
        );
        storage.store(&entry).await.unwrap();
        let path = storage.get_library_metadata_file_path(&entry.uuid);
        let first_inode = std::fs::metadata(&path).unwrap().ino();
        entry.file_size = 2048;
        storage.store(&entry).await.unwrap();
        let second_inode = std::fs::metadata(&path).unwrap().ino();
        assert_ne!(first_inode, second_inode, "store must replace the file by rename, not truncate in place");
        let loaded = storage.load_by_uuid(&entry.uuid).await.expect("stored entry loads");
        assert_eq!(loaded.file_size, 2048);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_delete_by_uuid_propagates_non_not_found_errors() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(dir.path().to_path_buf());
        storage.initialize().await.unwrap();
        let entry = MetadataCacheEntry::new(
            "/test/movie.mp4".to_string(),
            1024,
            1,
            MediaMetadata::Movie(MovieMetadata::default()),
        );
        storage.store(&entry).await.unwrap();
        let library_dir = dir.path().join(LIBRARY_PATH);
        let file_path = storage.get_library_metadata_file_path(&entry.uuid);

        // Without execute permission on the library directory the
        // exists check fails, so a delete that skips on that check
        // reports success while the row stays on disk.
        std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o444)).unwrap();
        if std::fs::metadata(&file_path).is_ok() {
            // Permitted to read anyway (for example as root): nothing to prove.
            std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let result = storage.delete_by_uuid(&entry.uuid).await;
        std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_err(), "a permission failure propagates instead of reading as already gone");
        assert_eq!(result.unwrap_err().kind(), std::io::ErrorKind::PermissionDenied);

        storage.delete_by_uuid(&entry.uuid).await.unwrap();
        assert!(storage.load_by_uuid(&entry.uuid).await.is_none());
        storage
            .delete_by_uuid("00000000-0000-4000-8000-000000000000")
            .await
            .expect("deleting a missing row stays a success");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_delete_by_uuid_without_thumbnail_refs_skips_listing() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(dir.path().to_path_buf());
        storage.initialize().await.unwrap();
        let entry = MetadataCacheEntry::new(
            "/test/movie.mp4".to_string(),
            1024,
            1_234_567_890,
            MediaMetadata::Movie(MovieMetadata::default()),
        );
        storage.store(&entry).await.unwrap();
        let library_dir = dir.path().join(LIBRARY_PATH);

        // Write+execute without read: the unlink succeeds, a listing
        // fails. A row without thumbnail references needs no listing,
        // so the delete still reports success.
        std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        if std::fs::read_dir(&library_dir).is_ok() {
            std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let result = storage.delete_by_uuid(&entry.uuid).await;
        std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_ok(), "no listing runs for a row without thumbnail references: {result:?}");
        assert!(storage.load_by_uuid(&entry.uuid).await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_delete_by_uuid_keeps_thumbnails_when_listing_fails() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(dir.path().to_path_buf());
        storage.initialize().await.unwrap();
        let mut entry = MetadataCacheEntry::new(
            "/test/movie.mp4".to_string(),
            1024,
            1_234_567_890,
            MediaMetadata::Movie(MovieMetadata::default()),
        );
        entry.thumbnail_hash = Some("thumb-keep-me".to_string());
        storage.store(&entry).await.unwrap();
        storage.store_thumbnail("thumb-keep-me", b"jpeg").await.unwrap();
        let library_dir = dir.path().join(LIBRARY_PATH);

        // The unlink succeeds but the reference listing fails: the
        // delete reports success and the thumbnail stays.
        std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o300)).unwrap();
        if std::fs::read_dir(&library_dir).is_ok() {
            std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
            return;
        }
        let result = storage.delete_by_uuid(&entry.uuid).await;
        std::fs::set_permissions(&library_dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(result.is_ok(), "a failed reference listing does not fail a completed unlink: {result:?}");
        assert!(storage.load_by_uuid(&entry.uuid).await.is_none());
        assert!(storage.has_thumbnail("thumb-keep-me").await);
    }

    #[tokio::test]
    async fn test_load_all_best_effort_skips_unreadable_entries() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(temp_dir.path().to_path_buf());
        storage.initialize().await.unwrap();
        let entry = MetadataCacheEntry::new(
            "/test/movie.mp4".to_string(),
            1024,
            1,
            MediaMetadata::Movie(MovieMetadata::default()),
        );
        storage.store(&entry).await.unwrap();
        tokio::fs::write(temp_dir.path().join(LIBRARY_PATH).join("broken.json"), "not json").await.unwrap();
        let best = storage.load_all_best_effort().await.expect("a listed directory loads best effort");
        assert_eq!(best.len(), 1);
        assert_eq!(best[0].uuid, entry.uuid);
        assert!(storage.load_all_complete().await.is_err(), "strict load still reports the broken entry");
    }

    #[tokio::test]
    async fn test_load_all_reports_a_failed_listing() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(temp_dir.path().to_path_buf());
        storage.initialize().await.unwrap();
        let entry = MetadataCacheEntry::new(
            "/test/movie.mp4".to_string(),
            1024,
            1,
            MediaMetadata::Movie(MovieMetadata::default()),
        );
        storage.store(&entry).await.unwrap();

        // Replace the catalog directory with a file, so listing it
        // fails in every environment. Both loads report the failure
        // instead of returning an empty catalog.
        let library_dir = temp_dir.path().join(LIBRARY_PATH);
        tokio::fs::remove_dir_all(&library_dir).await.unwrap();
        tokio::fs::write(&library_dir, b"occupied").await.unwrap();
        assert!(storage.load_all_best_effort().await.is_err(), "best effort load reports the failed listing");
        assert!(storage.load_all().await.is_err(), "load reports the failed listing");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn cleanup_orphaned_propagates_unreadable_row_and_treats_missing_catalog_as_empty() {
        let temp_dir = tempfile::tempdir().unwrap();
        let storage = MetadataStorage::new(temp_dir.path().to_path_buf());

        // No catalog directory yet: there is nothing to clean.
        assert_eq!(storage.cleanup_orphaned().await.unwrap(), 0);

        storage.initialize().await.unwrap();
        let entry = MetadataCacheEntry::new(
            "/test/movie.mp4".to_string(),
            1024,
            1,
            MediaMetadata::Movie(MovieMetadata::default()),
        );
        storage.store(&entry).await.unwrap();

        // A dangling .json link inside a catalog directory that
        // opened is a failed row read, not a missing catalog: the
        // cleanup reports it instead of silently cleaning nothing.
        std::os::unix::fs::symlink(
            temp_dir.path().join(LIBRARY_PATH).join("gone.json"),
            temp_dir.path().join(LIBRARY_PATH).join("broken.json"),
        )
        .unwrap();
        let err = storage.cleanup_orphaned().await.expect_err("an unreadable row propagates");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn initialize_succeeds_when_the_deezer_path_is_a_regular_file() {
        let temp_dir = tempfile::tempdir().unwrap();
        tokio::fs::write(temp_dir.path().join("deezer"), b"not a directory").await.unwrap();
        let storage = MetadataStorage::new(temp_dir.path().to_path_buf());
        storage.initialize().await.expect("general initialization must not require the deezer directory");
        assert!(temp_dir.path().join(LIBRARY_PATH).is_dir());
        assert!(temp_dir.path().join(THUMBNAILS_PATH).is_dir());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn nfo_sidecar_is_readable_for_media_servers_and_the_catalog_entry_is_not() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp_dir = tempfile::tempdir().expect("temp dir");
        let storage = MetadataStorage::new(temp_dir.path().to_path_buf());
        storage.initialize().await.expect("initialize");
        let entry = MetadataCacheEntry::new(
            temp_dir.path().join("movie.mkv").to_string_lossy().into_owned(),
            1024,
            1_234_567_890,
            MediaMetadata::Movie(MovieMetadata::default()),
        );
        storage.store(&entry).await.expect("store entry");
        storage.write_nfo(&entry).await.expect("write nfo");

        // Whatever the umask gives a plain file is what another account may read.
        let plain = temp_dir.path().join("plain");
        std::fs::write(&plain, b"x").expect("plain file");
        let mode = |path: &std::path::Path| std::fs::metadata(path).expect("metadata").permissions().mode() & 0o777;

        assert_eq!(mode(&temp_dir.path().join("movie.nfo")), mode(&plain));
        assert_eq!(mode(&storage.get_library_metadata_file_path(&entry.uuid)), 0o600);
    }
}
