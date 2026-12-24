//! Artist images from `TheAudioDB` and fanart.tv.
//!
//! A job looks up the artists of the published index that still
//! have no image. `TheAudioDB` is asked first, then fanart.tv. The
//! records live in a B+Tree file next to the `MusicBrainz` facts,
//! with the image files beside them. Only an artist name or a
//! `MusicBrainz` id leaves the server. The API keys never enter a
//! record, an error text or a log line: the `TheAudioDB` key is
//! part of the request path, so error texts carry no address.

use super::{
    deezer::{hash16, is_unknown_artist, json_text, read_image, read_json, DeezerError, DAY_SECS},
    lookup_store::{
        blocking, flush, read_all, read_record, take_stale, LookupRecord, StaleRecords, MAX_FAILURES_IN_A_ROW,
        WRITE_INTERVAL,
    },
};
use crate::library::{artists_match, normalize_match_text, MusicIndex};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
};
use tokio::{
    sync::Mutex,
    time::{sleep_until, Duration, Instant},
};
use tuliprox_btree::BPlusTreeQuery;
use tuliprox_core::{model::ArtistImagesConfig, utils::atomic_json_store::write_file_atomic};

/// File name of the records inside the artist images directory.
pub const ARTIST_IMAGES_FILE: &str = "artists.db";
const AUDIODB_BASE_URL: &str = "https://www.theaudiodb.com/api/v1/json";
const FANART_BASE_URL: &str = "https://webservice.fanart.tv/v3/music";
/// `TheAudioDB` allows one request per 2 seconds.
const AUDIODB_INTERVAL: Duration = Duration::from_millis(2_000);
/// fanart.tv allows one request per second.
const FANART_INTERVAL: Duration = Duration::from_millis(1_000);

/// The source one stored image came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtistImageSource {
    #[default]
    TheAudioDb,
    FanartTv,
}

/// What the lookups know about one artist. No file records a miss.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistImageRecord {
    pub updated_at: i64,
    /// Image file name inside the artist images directory.
    pub file: Option<String>,
    pub source: ArtistImageSource,
}

impl LookupRecord for ArtistImageRecord {
    fn updated_at(&self) -> i64 { self.updated_at }
}

impl ArtistImageRecord {
    /// Drops the name of an image file that is no longer in `dir`.
    fn forget_lost_file(&mut self, dir: &Path) {
        if self.file.as_ref().is_some_and(|file| !dir.join(file).exists()) {
            self.file = None;
        }
    }
}

/// The stored images of all artists, for one index build.
#[derive(Debug, Clone, Default)]
pub struct ArtistImages {
    records: HashMap<String, ArtistImageRecord>,
}

impl ArtistImages {
    /// Blocking. A missing file reads as empty; a read error is
    /// returned so the caller keeps the previous index.
    pub fn load(dir: &Path) -> io::Result<Self> {
        let mut records: HashMap<String, ArtistImageRecord> =
            read_all(&dir.join(ARTIST_IMAGES_FILE))?.into_iter().collect();
        // An image file that disappeared must not stay announced;
        // without a file on disk the artist counts as imageless.
        for record in records.values_mut() {
            record.forget_lost_file(dir);
        }
        Ok(Self { records })
    }

    #[must_use]
    pub fn artist_cover(&self, artist: &str, mbid: Option<&str>) -> Option<String> {
        if is_unknown_artist(artist) {
            return None;
        }
        let key = artist_image_key(artist, mbid)?;
        self.records.get(&key).and_then(|record| record.file.clone())
    }
}

/// One artist without a usable image.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArtistImageLookup {
    pub name: String,
    /// A validated `MusicBrainz` id, when the artist has one.
    pub mbid: Option<String>,
}

/// All artists of an index by their image key, with a lookup for
/// those that miss an image. Artists with an image are known but
/// not wanted, so their records stay.
pub struct ArtistImageLookups {
    by_key: BTreeMap<String, Option<ArtistImageLookup>>,
    /// Without it an artist may be missing here although it is in
    /// the library, so its record and image have to stay.
    complete: bool,
}

/// The record key of one artist. A valid `MusicBrainz` id belongs to the key, so two artists with one name keep
/// separate images. Without an id the normalized name alone is the key.
fn artist_image_key(name: &str, mbid: Option<&str>) -> Option<String> {
    let normalized = normalize_match_text(name);
    if normalized.is_empty() {
        return None;
    }
    Some(match mbid.filter(|id| is_valid_uuid(id)) {
        Some(id) => format!("{normalized}|{}", id.to_ascii_lowercase()),
        None => normalized,
    })
}

/// True for the hyphenated hex form of a `MusicBrainz` id. Only such
/// an id may enter a request address.
fn is_valid_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

/// Artists of the index without a cover. Unknown artists are
/// left out.
#[must_use]
pub fn artist_image_lookups(index: &MusicIndex) -> ArtistImageLookups {
    let mut lookups: BTreeMap<String, Option<ArtistImageLookup>> = BTreeMap::new();
    for artist in index.artists() {
        if is_unknown_artist(&artist.name) {
            continue;
        }
        let Some(key) = artist_image_key(&artist.name, artist.mb_artist_id.as_deref()) else {
            continue;
        };
        let lookup = artist.cover.is_none().then(|| ArtistImageLookup {
            name: artist.name.to_string(),
            mbid: artist.mb_artist_id.as_deref().filter(|id| is_valid_uuid(id)).map(str::to_string),
        });
        let slot: &mut Option<ArtistImageLookup> = lookups.entry(key).or_default();
        if lookup.is_some() {
            *slot = lookup;
        }
    }
    ArtistImageLookups { by_key: lookups, complete: !index.is_partial() }
}

/// A failed step of one lookup. No variant carries an address or
/// a key: the `TheAudioDB` key sits in the request path.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum ArtistImageError {
    #[error("rate limited (429)")]
    RateLimited,
    #[error("server error ({0})")]
    Server(u16),
    #[error("unexpected status ({0})")]
    Status(u16),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("request timed out")]
    Timeout,
    #[error("image exceeds the 2 MiB cap")]
    TooLarge,
    #[error("unexpected content type")]
    BadContentType,
    #[error("refused image URL")]
    InvalidImageUrl,
    #[error("image body is not a complete image")]
    InvalidImage,
}

impl ArtistImageError {
    /// Rate limiting, a refused key and server errors end the
    /// use of the source for this run.
    fn stops_source(&self) -> bool { matches!(self, Self::RateLimited | Self::Server(_) | Self::Status(401 | 403)) }
}

impl From<DeezerError> for ArtistImageError {
    fn from(err: DeezerError) -> Self {
        match err {
            DeezerError::RateLimited => Self::RateLimited,
            DeezerError::Server(status) => Self::Server(status),
            DeezerError::Status(status) => Self::Status(status),
            DeezerError::Timeout => Self::Timeout,
            DeezerError::TooLarge => Self::TooLarge,
            DeezerError::InvalidImage => Self::InvalidImage,
            DeezerError::BadContentType(_) => Self::BadContentType,
            DeezerError::InvalidImageUrl(_) => Self::InvalidImageUrl,
            // A transport text can carry the request address.
            DeezerError::Transport(_) => Self::Transport("request failed".to_string()),
        }
    }
}

/// The answer of one source for one artist.
enum SourceAnswer {
    Image(Vec<u8>, &'static str),
    Nothing,
    /// The source refuses further requests in this run.
    Stopped,
    /// A transport error, the next artist may work again.
    Failed,
}

/// The answer of all sources for one artist.
enum ArtistAnswer {
    Image(Vec<u8>, &'static str, ArtistImageSource),
    /// Every source that could be asked answered without a hit.
    Miss,
    /// A source stopped or none could be asked, so nothing is stored.
    NoStore,
    /// A transport error and no image from the other source.
    Transport,
}

fn is_domain_host(host: &str, domain: &str) -> bool {
    host == domain || host.strip_suffix(domain).is_some_and(|rest| rest.ends_with('.'))
}

fn key_usable(key: Option<&str>) -> bool {
    key.is_some_and(|value| !value.trim().is_empty() && !value.contains("${env:"))
}

async fn reserve_slot(next_slot: &Mutex<Instant>, interval: Duration) {
    let slot = {
        let mut next_slot = next_slot.lock().await;
        let slot = (*next_slot).max(Instant::now());
        *next_slot = slot + interval;
        slot
    };
    sleep_until(slot).await;
}

/// Rate-limited client of `TheAudioDB` and fanart.tv. The base
/// URLs and keys are fields so tests can point it at a local
/// mock server.
pub struct ArtistImageClient {
    http: reqwest::Client,
    image_http: reqwest::Client,
    theaudiodb_api_key: Option<String>,
    fanart_api_key: Option<String>,
    audiodb_url: String,
    fanart_url: String,
    audiodb_interval: Duration,
    fanart_interval: Duration,
    audiodb_next_slot: Mutex<Instant>,
    fanart_next_slot: Mutex<Instant>,
}

impl ArtistImageClient {
    /// `image_http` must not follow redirects itself.
    #[must_use]
    pub fn new(
        http: reqwest::Client,
        image_http: reqwest::Client,
        theaudiodb_api_key: Option<String>,
        fanart_api_key: Option<String>,
    ) -> Self {
        Self {
            http,
            image_http,
            theaudiodb_api_key,
            fanart_api_key,
            audiodb_url: AUDIODB_BASE_URL.to_string(),
            fanart_url: FANART_BASE_URL.to_string(),
            audiodb_interval: AUDIODB_INTERVAL,
            fanart_interval: FANART_INTERVAL,
            audiodb_next_slot: Mutex::new(Instant::now()),
            fanart_next_slot: Mutex::new(Instant::now()),
        }
    }

    fn has_audiodb_key(&self) -> bool { key_usable(self.theaudiodb_api_key.as_deref()) }

    fn has_fanart_key(&self) -> bool { key_usable(self.fanart_api_key.as_deref()) }

    fn has_any_key(&self) -> bool { self.has_audiodb_key() || self.has_fanart_key() }

    fn base_url(&self, source: ArtistImageSource) -> &str {
        match source {
            ArtistImageSource::TheAudioDb => &self.audiodb_url,
            ArtistImageSource::FanartTv => &self.fanart_url,
        }
    }

    fn check_image_url(&self, source: ArtistImageSource, url: &str) -> Result<(), DeezerError> {
        let refused = || DeezerError::InvalidImageUrl(String::new());
        // Tests serve the images from the base URL itself.
        if url.strip_prefix(self.base_url(source)).is_some_and(|path| path.starts_with('/')) {
            return Ok(());
        }
        let domain = match source {
            ArtistImageSource::TheAudioDb => "theaudiodb.com",
            ArtistImageSource::FanartTv => "fanart.tv",
        };
        let accepted = url::Url::parse(url).is_ok_and(|parsed| {
            parsed.scheme() == "https"
                && parsed.host_str().is_some_and(|host| is_domain_host(&host.to_ascii_lowercase(), domain))
        });
        if accepted {
            Ok(())
        } else {
            Err(refused())
        }
    }

    /// fanart.tv still hands out plain http addresses, its image host speaks https.
    fn secure_image_url(&self, source: ArtistImageSource, url: &str) -> String {
        match url.strip_prefix("http://") {
            Some(rest) if !url.starts_with(self.base_url(source)) => format!("https://{rest}"),
            _ => url.to_string(),
        }
    }

    async fn download(
        &self,
        source: ArtistImageSource,
        url: &str,
    ) -> Result<(Vec<u8>, &'static str), ArtistImageError> {
        let url = &self.secure_image_url(source, url);
        let checked = read_image(&self.image_http, url, &|candidate| self.check_image_url(source, candidate)).await;
        checked.map_err(ArtistImageError::from)
    }

    /// `TheAudioDB` image address of the artist. With a `MusicBrainz`
    /// id the entry with that id decides, without one the first
    /// entry whose name matches.
    async fn audiodb_thumb(&self, lookup: &ArtistImageLookup) -> Result<Option<String>, ArtistImageError> {
        let Some(key) = self.theaudiodb_api_key.as_deref().filter(|value| !value.trim().is_empty()) else {
            return Ok(None);
        };
        reserve_slot(&self.audiodb_next_slot, self.audiodb_interval).await;
        let request = match lookup.mbid.as_deref() {
            Some(mbid) => self.http.get(format!("{}/{key}/artist-mb.php", self.audiodb_url)).query(&[("i", mbid)]),
            None => self.http.get(format!("{}/{key}/search.php", self.audiodb_url)).query(&[("s", &lookup.name)]),
        };
        let json = read_json(request).await.map_err(ArtistImageError::from)?;
        let entries = json.get("artists").and_then(serde_json::Value::as_array);
        let found = entries.and_then(|entries| {
            entries.iter().find(|entry| match lookup.mbid.as_deref() {
                Some(mbid) => json_text(entry, "strMusicBrainzID").eq_ignore_ascii_case(mbid),
                None => artists_match(&json_text(entry, "strArtist"), &lookup.name),
            })
        });
        Ok(found.map(|entry| json_text(entry, "strArtistThumb")).filter(|thumb| !thumb.is_empty()))
    }

    /// fanart.tv image address of the artist. HTTP 404 is a miss.
    async fn fanart_thumb(&self, mbid: &str) -> Result<Option<String>, ArtistImageError> {
        let Some(key) = self.fanart_api_key.as_deref().filter(|value| !value.trim().is_empty()) else {
            return Ok(None);
        };
        reserve_slot(&self.fanart_next_slot, self.fanart_interval).await;
        let request = self.http.get(format!("{}/{mbid}", self.fanart_url)).query(&[("api_key", key)]);
        let json = match read_json(request).await {
            Err(DeezerError::Status(404)) => return Ok(None),
            Err(err) => return Err(ArtistImageError::from(err)),
            Ok(json) => json,
        };
        let first = json.get("artistthumb").and_then(serde_json::Value::as_array).and_then(|items| items.first());
        Ok(first.map(|entry| json_text(entry, "url")).filter(|thumb| !thumb.is_empty()))
    }

    /// The sources with a key, in the order they are asked.
    fn sources(&self) -> impl Iterator<Item = ArtistImageSource> {
        let audiodb = self.has_audiodb_key().then_some(ArtistImageSource::TheAudioDb);
        audiodb.into_iter().chain(self.has_fanart_key().then_some(ArtistImageSource::FanartTv))
    }

    async fn ask_source(&self, source: ArtistImageSource, lookup: &ArtistImageLookup) -> SourceAnswer {
        let address = match (source, lookup.mbid.as_deref()) {
            (ArtistImageSource::TheAudioDb, _) => self.audiodb_thumb(lookup).await,
            (ArtistImageSource::FanartTv, Some(mbid)) => self.fanart_thumb(mbid).await,
            (ArtistImageSource::FanartTv, None) => Ok(None),
        };
        let image = match address {
            Ok(Some(url)) => self.download(source, &url).await,
            Ok(None) => return SourceAnswer::Nothing,
            Err(err) => Err(err),
        };
        match image {
            Ok((bytes, extension)) => SourceAnswer::Image(bytes, extension),
            Err(err) if err.stops_source() => {
                warn!("Artist images: {source:?} is not asked again in this run: {err}");
                SourceAnswer::Stopped
            }
            Err(ArtistImageError::Timeout | ArtistImageError::Transport(_)) => SourceAnswer::Failed,
            Err(_) => SourceAnswer::Nothing,
        }
    }

    /// Asks the sources until one image is found. `stopped` holds
    /// the sources that are not asked again in this run.
    async fn ask(&self, lookup: &ArtistImageLookup, stopped: &mut Vec<ArtistImageSource>) -> ArtistAnswer {
        let (mut asked, mut all_answered, mut failed) = (false, true, false);
        for source in self.sources() {
            if stopped.contains(&source) {
                all_answered = false;
                continue;
            }
            // fanart.tv only knows MusicBrainz ids.
            if source == ArtistImageSource::FanartTv && lookup.mbid.is_none() {
                continue;
            }
            asked = true;
            match self.ask_source(source, lookup).await {
                SourceAnswer::Image(bytes, extension) => return ArtistAnswer::Image(bytes, extension, source),
                SourceAnswer::Nothing => {}
                SourceAnswer::Stopped => {
                    stopped.push(source);
                    all_answered = false;
                }
                SourceAnswer::Failed => failed = true,
            }
        }
        if failed {
            ArtistAnswer::Transport
        } else if asked && all_answered {
            ArtistAnswer::Miss
        } else {
            ArtistAnswer::NoStore
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ArtistImageRunSummary {
    pub looked_up: usize,
    /// Artists with a new image that is stored, which shows
    /// after an index rebuild.
    pub found: usize,
    pub stopped: bool,
}

/// Looks up the artists without a fresh record. The caller runs
/// one job at a time. `cancelled` is polled between artists.
/// Finished artists stay stored when the run stops, so the next
/// run continues behind them.
pub async fn run_artist_image_lookups(
    client: &ArtistImageClient,
    dir: &Path,
    config: &ArtistImagesConfig,
    artists: ArtistImageLookups,
    now_secs: i64,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> ArtistImageRunSummary {
    let mut summary = ArtistImageRunSummary::default();
    if !config.has_any_key() || !client.has_any_key() {
        return summary;
    }
    if let Err(err) = look_up_artists(client, dir, config, artists, now_secs, cancelled, &mut summary).await {
        warn!("Artist images in {} could not be stored: {err}", dir.display());
        summary.stopped = true;
    }
    if summary.looked_up > 0 {
        info!("Artist images: {} artists looked up, {} found", summary.looked_up, summary.found);
    }
    summary
}

/// Counts only what reached the disk: a count without a stored
/// record would rebuild the index and look up the same artists
/// again and again.
async fn store_records(
    path: &Path,
    pending: &mut Vec<(String, ArtistImageRecord)>,
    found: &mut usize,
    summary: &mut ArtistImageRunSummary,
) -> io::Result<()> {
    flush(path, pending).await?;
    summary.found += std::mem::take(found);
    Ok(())
}

/// The artists whose stored record names an image file that is
/// gone from `dir`.
async fn artists_with_lost_image(
    path: PathBuf,
    dir: PathBuf,
    artists: Vec<(String, ArtistImageLookup)>,
) -> io::Result<Vec<(String, ArtistImageLookup)>> {
    blocking(move || {
        if artists.is_empty() || !path.exists() {
            return Ok(Vec::new());
        }
        // One open file for all artists: most never had an image.
        let mut query = BPlusTreeQuery::<String, ArtistImageRecord>::try_new(&path)?;
        Ok(artists
            .into_iter()
            .filter(|(key, _)| {
                let record = query.query(key).ok().flatten();
                record.and_then(|record| record.file).is_some_and(|file| !dir.join(&file).exists())
            })
            .collect())
    })
    .await
}

/// Removes the image files no record names any more. Runs only
/// at the end of a complete run.
async fn sweep_unreferenced_files(dir: &Path, path: &Path) -> io::Result<()> {
    let (dir, path) = (dir.to_path_buf(), path.to_path_buf());
    blocking(move || {
        let referenced: HashSet<String> =
            read_all::<ArtistImageRecord>(&path)?.into_iter().filter_map(|(_, record)| record.file).collect();
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_image = entry
                .path()
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("jpg") || ext.eq_ignore_ascii_case("png"));
            if is_image && !referenced.contains(&name) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
        Ok(())
    })
    .await
}

/// The older record of one artist with a lost image dropped, so
/// a refresh miss does not resurrect its file name.
async fn older_record(path: &Path, dir: &Path, key: &str) -> io::Result<Option<ArtistImageRecord>> {
    let (path, dir, key) = (path.to_path_buf(), dir.to_path_buf(), key.to_string());
    blocking(move || {
        Ok(read_record::<ArtistImageRecord>(&path, &key).map(|mut older| {
            older.forget_lost_file(&dir);
            older
        }))
    })
    .await
}

async fn look_up_artists(
    client: &ArtistImageClient,
    dir: &Path,
    config: &ArtistImagesConfig,
    artists: ArtistImageLookups,
    now_secs: i64,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
    summary: &mut ArtistImageRunSummary,
) -> io::Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    let path = dir.join(ARTIST_IMAGES_FILE);
    let max_age = i64::from(config.cache_days.max(1)) * DAY_SECS;
    // A fresh record can name an image file that is gone from
    // disk; the index then counts the artist as imageless, so
    // its lookup runs again below.
    let wanted: Vec<(String, ArtistImageLookup)> = artists
        .by_key
        .iter()
        .filter_map(|(key, lookup)| lookup.as_ref().map(|lookup| (key.clone(), lookup.clone())))
        .collect();
    let tree_path = path.clone();
    let complete = artists.complete;
    let StaleRecords { lookups, gone } =
        blocking(move || take_stale::<ArtistImageRecord, _>(&tree_path, artists.by_key, now_secs, max_age, complete))
            .await?;
    let mut lookups = lookups;
    let known: HashSet<String> = lookups.iter().map(|(key, _)| key.clone()).collect();
    let lost = artists_with_lost_image(path.clone(), dir.to_path_buf(), wanted).await?;
    lookups.extend(lost.into_iter().filter(|(key, _)| !known.contains(key)));
    for key in gone {
        for extension in ["jpg", "png"] {
            // Most artists have no image of ours, so a missing
            // file is normal.
            let _ = tokio::fs::remove_file(dir.join(format!("{}.{extension}", hash16(&key)))).await;
        }
    }
    let miss_source =
        if client.has_audiodb_key() { ArtistImageSource::TheAudioDb } else { ArtistImageSource::FanartTv };
    let mut pending: Vec<(String, ArtistImageRecord)> = Vec::new();
    let mut found = 0;
    let mut failures = 0;
    let mut stopped = Vec::new();
    for (key, lookup) in lookups {
        if cancelled() {
            summary.stopped = true;
            break;
        }
        let answer = client.ask(&lookup, &mut stopped).await;
        let mut record = match answer {
            ArtistAnswer::Image(_, _, source) => ArtistImageRecord { updated_at: now_secs, file: None, source },
            ArtistAnswer::Miss => ArtistImageRecord { updated_at: now_secs, file: None, source: miss_source },
            ArtistAnswer::NoStore => continue,
            ArtistAnswer::Transport => {
                failures += 1;
                if failures >= MAX_FAILURES_IN_A_ROW {
                    warn!("Artist image lookups stopped after repeated transport failures");
                    summary.stopped = true;
                    break;
                }
                continue;
            }
        };
        failures = 0;
        summary.looked_up += 1;
        if let ArtistAnswer::Image(bytes, extension, _) = answer {
            let file = format!("{}.{extension}", hash16(&key));
            write_file_atomic(&dir.join(&file), &bytes).await.map_err(io::Error::other)?;
            record.file = Some(file);
            found += 1;
        } else if record.file.is_none() {
            // A refresh that finds nothing keeps an older image
            // whose file is still on disk.
            if let Some(older) = older_record(&path, dir, &key).await? {
                if older.file.is_some() {
                    record.file = older.file;
                    record.source = older.source;
                }
            }
        }
        pending.push((key, record));
        if pending.len() >= WRITE_INTERVAL {
            store_records(&path, &mut pending, &mut found, summary).await?;
        }
    }
    store_records(&path, &mut pending, &mut found, summary).await?;
    if complete && !summary.stopped {
        sweep_unreferenced_files(dir, &path).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        super::deezer::tests::{start_mock, MockServer, REAL_JPEG},
        artist_image_lookups, is_domain_host, is_valid_uuid, run_artist_image_lookups, ArtistImageClient,
        ArtistImageRecord, ArtistImageSource, ArtistImages, ARTIST_IMAGES_FILE,
    };
    use crate::library::{
        music_index::MusicCover, DeezerArtwork, MediaMetadata, MetadataCacheEntry, MusicIndex, MusicLookups,
        MusicMetadata, MusicScanDir,
    };
    use shared::model::LibraryContentType;
    use std::{collections::BTreeMap, path::Path, time::Duration};
    use tokio::{sync::Mutex, time::Instant};
    use tuliprox_core::model::ArtistImagesConfig;

    const NOW: i64 = 1_700_000_000;
    const MBID: &str = "123e4567-e89b-12d3-a456-426614174000";
    const ADB_KEY: &str = "test-adb-key";
    const FANART_KEY: &str = "test-fanart-key";

    fn config() -> ArtistImagesConfig {
        ArtistImagesConfig {
            theaudiodb_api_key: Some(ADB_KEY.to_string()),
            fanart_api_key: Some(FANART_KEY.to_string()),
            cache_days: 30,
        }
    }

    fn client(base: &str, audiodb_key: Option<&str>, fanart_key: Option<&str>) -> ArtistImageClient {
        let build = || reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build();
        ArtistImageClient {
            http: build().expect("client"),
            image_http: build().expect("image client"),
            theaudiodb_api_key: audiodb_key.map(str::to_string),
            fanart_api_key: fanart_key.map(str::to_string),
            audiodb_url: base.to_string(),
            fanart_url: base.to_string(),
            audiodb_interval: Duration::ZERO,
            fanart_interval: Duration::ZERO,
            audiodb_next_slot: Mutex::new(Instant::now()),
            fanart_next_slot: Mutex::new(Instant::now()),
        }
    }

    fn host_of(text: &str) -> String {
        text.lines()
            .find_map(|line| {
                let lower = line.to_ascii_lowercase();
                lower
                    .strip_prefix("host:")
                    .map(|_| line.split_once(':').map_or("127.0.0.1", |(_, value)| value.trim()).to_string())
            })
            .unwrap_or_else(|| "127.0.0.1".to_string())
    }

    fn track(file: &str, metadata: MusicMetadata) -> MetadataCacheEntry {
        MetadataCacheEntry::new(format!("/lib/{file}"), 1, 1, MediaMetadata::Music(metadata))
    }

    fn song(artist: &str, mbid: Option<&str>) -> MusicMetadata {
        MusicMetadata {
            title: "Song".to_string(),
            artist: artist.to_string(),
            album: "Album".to_string(),
            mb_artist_id: mbid.map(str::to_string),
            mb_album_artist_id: mbid.map(str::to_string),
            ..MusicMetadata::default()
        }
    }

    fn index(entries: &[MetadataCacheEntry], images: &ArtistImages) -> MusicIndex {
        index_with(entries, &DeezerArtwork::default(), images)
    }

    fn index_with(entries: &[MetadataCacheEntry], deezer: &DeezerArtwork, images: &ArtistImages) -> MusicIndex {
        let dir = MusicScanDir {
            path: "/lib".to_string(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        };
        let facts = crate::library::MusicBrainzFacts::default();
        let lookups = MusicLookups { deezer, facts: &facts, artist_images: images };
        MusicIndex::build_with_lookups(entries, &[dir], "", lookups, &BTreeMap::new())
    }

    fn load(dir: &Path) -> ArtistImages { ArtistImages::load(dir).expect("images load") }

    fn record(dir: &Path, artist: &str, mbid: Option<&str>) -> Option<ArtistImageRecord> {
        let key = super::artist_image_key(artist, mbid)?;
        load(dir).records.get(&key).cloned()
    }

    async fn run(server: &MockServer, dir: &Path, index: &MusicIndex, now: i64) -> (usize, usize, bool) {
        run_with(server, dir, index, now, Some(ADB_KEY), Some(FANART_KEY)).await
    }

    async fn run_with(
        server: &MockServer,
        dir: &Path,
        index: &MusicIndex,
        now: i64,
        audiodb_key: Option<&str>,
        fanart_key: Option<&str>,
    ) -> (usize, usize, bool) {
        let mut settings = config();
        settings.theaudiodb_api_key = audiodb_key.map(str::to_string);
        settings.fanart_api_key = fanart_key.map(str::to_string);
        let client = client(&server.base, audiodb_key, fanart_key);
        let summary =
            run_artist_image_lookups(&client, dir, &settings, artist_image_lookups(index), now, &|| false).await;
        (summary.looked_up, summary.found, summary.stopped)
    }

    /// Both sources answer; `TheAudioDB` names the artist by the
    /// id even under another spelling.
    async fn both_hit_server() -> MockServer {
        start_mock(|path: &str, text: &str| {
            let host = host_of(text);
            if path.starts_with("/img/") {
                return (200, "image/jpeg", REAL_JPEG.to_vec());
            }
            if path.contains("artist-mb.php") {
                let body = format!(
                    "{{\"artists\":[{{\"idArtist\":\"1\",\"strArtist\":\"Someone Else\",\"strMusicBrainzID\":\"{MBID}\",\"strArtistThumb\":\"http://{host}/img/adb.jpg\"}}]}}"
                );
                return (200, "application/json", body.into_bytes());
            }
            if path.contains("search.php") {
                let body = format!(
                    "{{\"artists\":[{{\"idArtist\":\"2\",\"strArtist\":\"Artist\",\"strArtistThumb\":\"http://{host}/img/adb.jpg\"}}]}}"
                );
                return (200, "application/json", body.into_bytes());
            }
            if path.starts_with("/v3/music/") || path.contains(&format!("/{MBID}")) {
                let body = format!("{{\"artistthumb\":[{{\"url\":\"http://{host}/img/fanart.jpg\"}}]}}");
                return (200, "application/json", body.into_bytes());
            }
            (404, "text/plain", Vec::new())
        })
        .await
    }

    #[tokio::test]
    async fn image_from_theaudiodb_by_id_fills_the_artist_and_stays_fresh() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = both_hit_server().await;
        let entries = [track("a/1.mp3", song("Artist", Some(MBID)))];
        let bare = index(&entries, &ArtistImages::default());
        assert_eq!(bare.artists()[0].cover, None);

        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (1, 1, false));
        assert_eq!(server.count("artist-mb.php"), 1);
        assert_eq!(server.count("fanart"), 0, "fanart.tv is not asked after a hit");
        assert_eq!(server.count("/img/adb.jpg"), 1);

        let stored = record(dir.path(), "Artist", Some(MBID)).expect("a stored record");
        assert_eq!(stored.source, ArtistImageSource::TheAudioDb);
        assert_eq!(stored.updated_at, NOW);
        let file = stored.file.clone().expect("a stored file");
        assert_eq!(std::fs::read(dir.path().join(&file)).expect("image"), REAL_JPEG);

        let filled = index(&entries, &load(dir.path()));
        assert_eq!(filled.artists()[0].cover, Some(MusicCover::ArtistImage(file.as_str().into())));
        assert_eq!(run(&server, dir.path(), &filled, NOW + 1).await, (0, 0, false), "nothing is asked twice");
        assert_eq!(server.count("artist-mb.php"), 1);
        server.stop();
    }

    #[tokio::test]
    async fn a_theaudiodb_miss_falls_back_to_fanart() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            let host = host_of(text);
            if path.starts_with("/img/") {
                return (200, "image/jpeg", REAL_JPEG.to_vec());
            }
            if path.contains("artist-mb.php") {
                return (200, "application/json", br#"{"artists":null}"#.to_vec());
            }
            if path.contains(&format!("/{MBID}")) {
                let body = format!("{{\"artistthumb\":[{{\"url\":\"http://{host}/img/fanart.jpg\"}}]}}");
                return (200, "application/json", body.into_bytes());
            }
            (404, "text/plain", Vec::new())
        })
        .await;
        let entries = [track("a/1.mp3", song("Artist", Some(MBID)))];
        let bare = index(&entries, &ArtistImages::default());
        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (1, 1, false));
        assert_eq!(server.count("artist-mb.php"), 1, "TheAudioDB is asked first");
        assert_eq!(server.count(&format!("/{MBID}")), 1, "fanart.tv is asked after the miss");
        let stored = record(dir.path(), "Artist", Some(MBID)).expect("a stored record");
        assert_eq!(stored.source, ArtistImageSource::FanartTv);
        let file = stored.file.expect("a stored file");
        assert_eq!(std::fs::read(dir.path().join(&file)).expect("image"), REAL_JPEG);
        server.stop();
    }

    #[tokio::test]
    async fn image_from_theaudiodb_by_name_without_an_id() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = both_hit_server().await;
        let entries = [track("a/1.mp3", song("Artist", None))];
        let bare = index(&entries, &ArtistImages::default());
        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (1, 1, false));
        assert_eq!(server.count("search.php"), 1);
        assert_eq!(server.count("artist-mb.php"), 0);
        assert!(record(dir.path(), "Artist", None).and_then(|record| record.file).is_some());
        server.stop();
    }

    #[tokio::test]
    async fn a_wrong_name_is_a_stored_miss_that_stays_fresh() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            let host = host_of(text);
            if path.contains("search.php") {
                let body = format!(
                    "{{\"artists\":[{{\"strArtist\":\"Other Artist\",\"strArtistThumb\":\"http://{host}/img/x.jpg\"}}]}}"
                );
                return (200, "application/json", body.into_bytes());
            }
            if path.starts_with("/img/") {
                return (200, "image/jpeg", REAL_JPEG.to_vec());
            }
            (404, "text/plain", Vec::new())
        })
        .await;
        let entries = [track("a/1.mp3", song("Artist", None))];
        let bare = index(&entries, &ArtistImages::default());
        // No MusicBrainz id: fanart.tv cannot be asked.
        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (1, 0, false));
        assert_eq!(
            record(dir.path(), "Artist", None),
            Some(ArtistImageRecord { updated_at: NOW, file: None, source: ArtistImageSource::TheAudioDb })
        );
        assert_eq!(server.count("/img/x.jpg"), 0, "a wrong-name image is never downloaded");
        assert_eq!(run(&server, dir.path(), &bare, NOW + 29 * 86_400).await, (0, 0, false), "the miss stays fresh");
        assert_eq!(
            run(&server, dir.path(), &bare, NOW + 30 * 86_400).await,
            (1, 0, false),
            "the stale miss is asked again"
        );
        server.stop();
    }

    #[tokio::test]
    async fn a_miss_of_both_sources_is_stored_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, _text: &str| {
            if path.contains("artist-mb.php") {
                return (200, "application/json", br#"{"artists":null}"#.to_vec());
            }
            (404, "text/plain", Vec::new())
        })
        .await;
        let entries = [track("a/1.mp3", song("Artist", Some(MBID)))];
        let bare = index(&entries, &ArtistImages::default());
        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (1, 0, false));
        assert_eq!(server.count("artist-mb.php"), 1);
        assert_eq!(server.count(&format!("/{MBID}")), 1, "a fanart 404 answers as a miss");
        assert_eq!(
            record(dir.path(), "Artist", Some(MBID)),
            Some(ArtistImageRecord { updated_at: NOW, file: None, source: ArtistImageSource::TheAudioDb })
        );
        assert_eq!(run(&server, dir.path(), &bare, NOW + 1).await, (0, 0, false));
        server.stop();
    }

    #[tokio::test]
    async fn each_stop_status_ends_its_source_without_storing_a_miss() {
        for status in [429_u16, 401, 403, 500, 503] {
            let dir = tempfile::tempdir().expect("tempdir");
            let server = start_mock(move |path: &str, _text: &str| {
                if path.contains("artist-mb.php") {
                    return (status, "text/plain", Vec::new());
                }
                (404, "text/plain", Vec::new())
            })
            .await;
            let entries = [track("a/1.mp3", song("Artist", Some(MBID)))];
            let bare = index(&entries, &ArtistImages::default());
            let (looked_up, found, stopped) = run(&server, dir.path(), &bare, NOW).await;
            assert_eq!((found, stopped), (0, false), "status {status}");
            assert_eq!(looked_up, 0, "status {status}: nothing is stored");
            assert_eq!(record(dir.path(), "Artist", Some(MBID)), None, "status {status}");
            assert_eq!(server.count("artist-mb.php"), 1, "status {status}");
            assert_eq!(server.count(&format!("/{MBID}")), 1, "status {status}: fanart still goes on");
            server.stop();
        }
    }

    #[tokio::test]
    async fn a_stop_status_of_the_second_source_stores_no_miss_either() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, _text: &str| {
            if path.contains("artist-mb.php") {
                return (200, "application/json", br#"{"artists":null}"#.to_vec());
            }
            (503, "text/plain", Vec::new())
        })
        .await;
        let entries = [track("a/1.mp3", song("Artist", Some(MBID)))];
        let bare = index(&entries, &ArtistImages::default());
        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (0, 0, false));
        assert_eq!(record(dir.path(), "Artist", Some(MBID)), None);
        server.stop();
    }

    #[tokio::test]
    async fn an_unreachable_first_source_does_not_hide_the_second_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = both_hit_server().await;
        let mut client = client(&server.base, Some(ADB_KEY), Some(FANART_KEY));
        client.audiodb_url = "http://127.0.0.1:9".to_string();
        let entries = [
            track("a/1.mp3", song("Artist", Some(MBID))),
            // Without an id only the unreachable source could answer.
            track("b/1.mp3", song("Nameless", None)),
        ];
        let bare = index(&entries, &ArtistImages::default());
        let lookups = artist_image_lookups(&bare);
        let summary = run_artist_image_lookups(&client, dir.path(), &config(), lookups, NOW, &|| false).await;
        assert_eq!((summary.looked_up, summary.found, summary.stopped), (1, 1, false));
        assert_eq!(
            record(dir.path(), "Artist", Some(MBID)).map(|record| record.source),
            Some(ArtistImageSource::FanartTv)
        );
        assert_eq!(record(dir.path(), "Nameless", None), None);
        server.stop();
    }

    #[test]
    fn plain_image_addresses_are_asked_over_https() {
        let client = client("http://127.0.0.1:9", None, Some(FANART_KEY));
        let secure = |url| client.secure_image_url(ArtistImageSource::FanartTv, url);
        assert_eq!(secure("http://assets.fanart.tv/a.jpg"), "https://assets.fanart.tv/a.jpg");
        assert_eq!(secure("https://assets.fanart.tv/a.jpg"), "https://assets.fanart.tv/a.jpg");
        assert_eq!(secure("http://127.0.0.1:9/a.jpg"), "http://127.0.0.1:9/a.jpg");
    }

    #[tokio::test]
    async fn a_foreign_image_host_is_refused_and_counts_as_a_miss() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, _text: &str| {
            if path.contains("artist-mb.php") {
                let body = format!(
                    "{{\"artists\":[{{\"strArtist\":\"Artist\",\"strMusicBrainzID\":\"{MBID}\",\"strArtistThumb\":\"https://evil.example/img.jpg\"}}]}}"
                );
                return (200, "application/json", body.into_bytes());
            }
            (404, "text/plain", Vec::new())
        })
        .await;
        let entries = [track("a/1.mp3", song("Artist", Some(MBID)))];
        let bare = index(&entries, &ArtistImages::default());
        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (1, 0, false));
        assert_eq!(record(dir.path(), "Artist", Some(MBID)).and_then(|record| record.file), None);
        assert_eq!(server.count("evil.example"), 0, "no request leaves for a foreign host");
        server.stop();
    }

    #[tokio::test]
    async fn an_oversized_image_counts_as_a_miss_of_its_source() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            let host = host_of(text);
            if path.starts_with("/img/big.jpg") {
                return (200, "image/jpeg", vec![0xff_u8; 2 * 1024 * 1024 + 1]);
            }
            if path.starts_with("/img/") {
                return (200, "image/jpeg", REAL_JPEG.to_vec());
            }
            if path.contains("artist-mb.php") {
                let body = format!(
                    "{{\"artists\":[{{\"strMusicBrainzID\":\"{MBID}\",\"strArtistThumb\":\"http://{host}/img/big.jpg\"}}]}}"
                );
                return (200, "application/json", body.into_bytes());
            }
            if path.contains(&format!("/{MBID}")) {
                let body = format!("{{\"artistthumb\":[{{\"url\":\"http://{host}/img/fanart.jpg\"}}]}}");
                return (200, "application/json", body.into_bytes());
            }
            (404, "text/plain", Vec::new())
        })
        .await;
        let entries = [track("a/1.mp3", song("Artist", Some(MBID)))];
        let bare = index(&entries, &ArtistImages::default());
        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (1, 1, false));
        assert_eq!(
            record(dir.path(), "Artist", Some(MBID)).map(|record| record.source),
            Some(ArtistImageSource::FanartTv)
        );
        server.stop();
    }

    #[tokio::test]
    async fn the_key_stays_out_of_every_error_text() {
        let dead = ArtistImageClient {
            http: reqwest::Client::builder().no_proxy().build().expect("client"),
            image_http: reqwest::Client::builder().no_proxy().build().expect("image client"),
            theaudiodb_api_key: Some("SECRET-ADB-KEY".to_string()),
            fanart_api_key: Some("SECRET-FANART-KEY".to_string()),
            audiodb_url: "http://127.0.0.1:9".to_string(),
            fanart_url: "http://127.0.0.1:9".to_string(),
            audiodb_interval: Duration::ZERO,
            fanart_interval: Duration::ZERO,
            audiodb_next_slot: Mutex::new(Instant::now()),
            fanart_next_slot: Mutex::new(Instant::now()),
        };
        let lookup = super::ArtistImageLookup { name: "Artist".to_string(), mbid: Some(MBID.to_string()) };
        let audiodb_err = dead.audiodb_thumb(&lookup).await.expect_err("a closed port fails");
        let fanart_err = dead.fanart_thumb(MBID).await.expect_err("a closed port fails");
        for text in [audiodb_err.to_string(), fanart_err.to_string()] {
            assert!(!text.contains("SECRET-ADB-KEY"), "adb key in error text: {text}");
            assert!(!text.contains("SECRET-FANART-KEY"), "fanart key in error text: {text}");
            assert!(!text.contains("127.0.0.1"), "address in error text: {text}");
            assert!(!text.contains("theaudiodb"), "host in error text: {text}");
            assert!(!text.contains("fanart"), "host in error text: {text}");
        }
        let refused = dead.check_image_url(ArtistImageSource::TheAudioDb, "https://evil.example/x.jpg");
        let text = refused.expect_err("a foreign host is refused").to_string();
        assert!(!text.contains("evil.example"), "host in error text: {text}");
        assert!(!text.contains("SECRET-ADB-KEY"), "key in error text: {text}");
    }

    #[tokio::test]
    async fn a_lost_image_file_is_looked_up_again_after_a_rebuild() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = both_hit_server().await;
        let entries = [track("a/1.mp3", song("Artist", Some(MBID)))];
        assert_eq!(run(&server, dir.path(), &index(&entries, &ArtistImages::default()), NOW).await, (1, 1, false));
        let file = record(dir.path(), "Artist", Some(MBID)).and_then(|record| record.file).expect("a stored file");
        std::fs::remove_file(dir.path().join(&file)).expect("remove the image");

        let images = load(dir.path());
        assert_eq!(images.artist_cover("Artist", Some(MBID)), None, "the missing file is no longer announced");
        let rebuilt = index(&entries, &images);
        assert_eq!(rebuilt.artists()[0].cover, None);
        assert!(record(dir.path(), "Artist", Some(MBID)).is_some(), "the record stays");
        assert_eq!(run(&server, dir.path(), &rebuilt, NOW + 1).await, (1, 1, false), "the image is fetched again");
        assert!(dir.path().join(&file).exists(), "the image file is back on disk");
        server.stop();
    }

    #[tokio::test]
    async fn deezer_stays_in_front_of_a_stored_artist_image() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = both_hit_server().await;
        let entries = [track("a/1.mp3", song("Artist", Some(MBID)))];
        assert_eq!(run(&server, dir.path(), &index(&entries, &ArtistImages::default()), NOW).await, (1, 1, false));
        let images = load(dir.path());
        let mut deezer = DeezerArtwork::default();
        deezer.artists.insert(crate::library::artist_cache_key("Artist"), "deezer-artist.jpg".to_string());
        let filled = index_with(&entries, &deezer, &images);
        assert_eq!(
            filled.artists()[0].cover,
            Some(MusicCover::Deezer("deezer-artist.jpg".into())),
            "the Deezer cover wins"
        );
        server.stop();
    }

    #[tokio::test]
    async fn two_artists_with_one_name_and_different_ids_keep_separate_images() {
        const OTHER_MBID: &str = "123e4567-e89b-12d3-a456-426614174001";
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            let host = host_of(text);
            if path.contains("artist-mb.php") && path.contains(OTHER_MBID) {
                let body = format!(
                    "{{\"artists\":[{{\"strMusicBrainzID\":\"{OTHER_MBID}\",\"strArtistThumb\":\"http://{host}/img/two.jpg\"}}]}}"
                );
                return (200, "application/json", body.into_bytes());
            }
            if path.contains("artist-mb.php") {
                let body = format!(
                    "{{\"artists\":[{{\"strMusicBrainzID\":\"{MBID}\",\"strArtistThumb\":\"http://{host}/img/one.jpg\"}}]}}"
                );
                return (200, "application/json", body.into_bytes());
            }
            if path.starts_with("/img/") {
                return (200, "image/jpeg", REAL_JPEG.to_vec());
            }
            (404, "text/plain", Vec::new())
        })
        .await;
        let entries =
            [track("a/1.mp3", song("Artist", Some(MBID))), track("b/2.mp3", song("Artist", Some(OTHER_MBID)))];
        let bare = index(&entries, &ArtistImages::default());
        assert_eq!(bare.artists().len(), 2);

        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (2, 2, false));
        assert_eq!(server.count("artist-mb.php"), 2);

        let filled = index(&entries, &load(dir.path()));
        let covers: Vec<String> = filled
            .artists()
            .iter()
            .filter_map(|artist| match &artist.cover {
                Some(MusicCover::ArtistImage(file)) => Some(file.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(covers.len(), 2, "both artists get their own stored image");
        assert_ne!(covers[0], covers[1], "the two ids do not share one image file");
        server.stop();
    }

    #[test]
    fn uuid_and_host_checks_take_exact_values() {
        assert!(is_valid_uuid(MBID));
        assert!(is_valid_uuid("123E4567-E89B-12D3-A456-426614174000"));
        assert!(!is_valid_uuid("ar-mb"));
        assert!(!is_valid_uuid("123e4567-e89b-12d3-a456-42661417400"));
        assert!(!is_valid_uuid("123e4567-e89b-12d3-a456-42661417400g"));
        assert!(!is_valid_uuid("123e4567xe89b-12d3-a456-426614174000"));
        assert!(is_domain_host("theaudiodb.com", "theaudiodb.com"));
        assert!(is_domain_host("www.theaudiodb.com", "theaudiodb.com"));
        assert!(!is_domain_host("eviltheaudiodb.com", "theaudiodb.com"));
        assert!(!is_domain_host("theaudiodb.com.evil.example", "theaudiodb.com"));
        assert!(is_domain_host("webservice.fanart.tv", "fanart.tv"));
        assert!(!is_domain_host("fanart.tv.evil.example", "fanart.tv"));
    }

    #[tokio::test]
    async fn a_damaged_file_is_an_error_and_a_missing_one_is_empty() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = ArtistImages::load(dir.path()).expect("a missing file is no error");
        assert_eq!(missing.artist_cover("Artist", None), None);
        std::fs::write(dir.path().join(ARTIST_IMAGES_FILE), b"garbage bytes that are not a database".repeat(64))
            .expect("write a damaged file");
        assert!(ArtistImages::load(dir.path()).is_err(), "a damaged file must not read as empty");
        let server = both_hit_server().await;
        let entries = [track("a/1.mp3", song("Artist", Some(MBID)))];
        let bare = index(&entries, &ArtistImages::default());
        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (1, 1, false), "the run rebuilds the file");
        assert!(ArtistImages::load(dir.path()).is_ok());
        server.stop();
    }

    #[tokio::test]
    async fn without_any_key_nothing_is_asked_or_stored() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = both_hit_server().await;
        let entries = [track("a/1.mp3", song("Artist", Some(MBID)))];
        let bare = index(&entries, &ArtistImages::default());
        assert_eq!(run_with(&server, dir.path(), &bare, NOW, None, None).await, (0, 0, false));
        assert_eq!(server.count("/"), 0);
        assert!(!dir.path().join(ARTIST_IMAGES_FILE).exists());
        server.stop();
    }

    #[tokio::test]
    async fn an_unreferenced_file_is_removed_at_the_end_of_a_complete_run() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = both_hit_server().await;
        let entries = [track("a/1.mp3", song("Artist", Some(MBID)))];
        assert_eq!(run(&server, dir.path(), &index(&entries, &ArtistImages::default()), NOW).await, (1, 1, false));
        let kept = record(dir.path(), "Artist", Some(MBID)).and_then(|record| record.file).expect("a stored file");
        std::fs::write(dir.path().join("orphan.jpg"), b"x").expect("write an orphan");
        assert_eq!(run(&server, dir.path(), &index(&entries, &load(dir.path())), NOW + 1).await, (0, 0, false));
        assert!(dir.path().join(&kept).exists(), "the referenced file stays");
        assert!(!dir.path().join("orphan.jpg").exists(), "the unreferenced file is removed");
        server.stop();
    }
}
