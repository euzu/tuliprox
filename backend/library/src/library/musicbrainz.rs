//! Album facts from `MusicBrainz` and covers from the Cover Art Archive.
//!
//! A job looks up the albums of the library that miss a year, a genre, a cover
//! or the release group id. The facts only fill empty fields, and never the
//! artist and album ids an album or artist is grouped by, because a new id
//! would cut its play counts and ratings off.

use super::{
    deezer::{
        hash16, is_unknown_album, is_unknown_artist, json_text, query_term, read_image, read_json, DeezerError,
        DAY_SECS,
    },
    lookup_store::{
        blocking, flush, read_all, read_record, take_stale, LookupRecord, StaleRecords, MAX_FAILURES_IN_A_ROW,
        WRITE_INTERVAL,
    },
};
use crate::library::{
    album_cache_key, artists_match, normalize_match_text, DeezerArtwork, MetadataCacheEntry, MusicIndex, MusicLookups,
    MusicScanDir, TrackMetadataOverride,
};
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
use tuliprox_core::{model::MusicBrainzConfig, utils::atomic_json_store::write_file_atomic};

/// File name of the records inside the `MusicBrainz` directory.
pub const MUSICBRAINZ_ALBUMS_FILE: &str = "albums.db";
const SEARCH_LIMIT: usize = 10;
/// `MusicBrainz` allows one request per second and address.
const REQUEST_INTERVAL: Duration = Duration::from_millis(1_100);
/// `MusicBrainz` refuses clients that do not name themselves.
const USER_AGENT: &str = concat!("tuliprox/", env!("CARGO_PKG_VERSION"), " (https://github.com/euzu/tuliprox)");

/// What `MusicBrainz` knows about one album. Empty fields record a miss.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AlbumFacts {
    pub updated_at: i64,
    pub release_group_id: Option<String>,
    pub artist_id: Option<String>,
    pub year: Option<u32>,
    pub genre: Option<String>,
    /// Cover file name inside the `MusicBrainz` directory.
    pub cover_file: Option<String>,
}

impl LookupRecord for AlbumFacts {
    fn updated_at(&self) -> i64 { self.updated_at }
}

impl AlbumFacts {
    /// Drops the name of a cover file that is no longer in `dir`.
    fn forget_lost_cover(&mut self, dir: &Path) {
        if self.cover_file.as_ref().is_some_and(|file| !dir.join(file).exists()) {
            self.cover_file = None;
        }
    }

    /// Keeps what an older lookup found and this one did not.
    fn or(self, older: Self) -> Self {
        Self {
            updated_at: self.updated_at,
            release_group_id: self.release_group_id.or(older.release_group_id),
            artist_id: self.artist_id.or(older.artist_id),
            year: self.year.or(older.year),
            genre: self.genre.or(older.genre),
            cover_file: self.cover_file.or(older.cover_file),
        }
    }
}

/// The stored facts of all albums, for one index build.
#[derive(Debug, Clone, Default)]
pub struct MusicBrainzFacts {
    albums: HashMap<String, AlbumFacts>,
}

impl MusicBrainzFacts {
    /// Blocking. A missing file reads as no facts; a read error is
    /// returned so the caller keeps the previous facts or index.
    pub fn load(dir: &Path) -> io::Result<Self> {
        let mut albums: HashMap<String, AlbumFacts> =
            read_all(&dir.join(MUSICBRAINZ_ALBUMS_FILE))?.into_iter().collect();
        // A cover file that disappeared must not stay announced; without a file
        // on disk the album counts as missing its cover and is looked up again.
        for facts in albums.values_mut() {
            facts.forget_lost_cover(dir);
        }
        Ok(Self { albums })
    }

    #[must_use]
    pub fn album(&self, artist: &str, album: &str) -> Option<&AlbumFacts> {
        if self.albums.is_empty() {
            return None;
        }
        self.albums.get(&album_cache_key(artist, album))
    }

    #[cfg(test)]
    pub(crate) fn with_album(artist: &str, album: &str, facts: AlbumFacts) -> Self {
        Self { albums: HashMap::from([(album_cache_key(artist, album), facts)]) }
    }
}

/// One album with at least one empty field.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumLookup {
    pub artist: String,
    pub album: String,
    pub genre_missing: bool,
    pub cover_missing: bool,
}

/// All albums of an index by record key, with a lookup for those that miss
/// something.
pub struct AlbumLookups {
    by_key: BTreeMap<String, Option<AlbumLookup>>,
    /// Without it an album may be missing here although it is in the library,
    /// so its record and cover have to stay.
    complete: bool,
}

/// Albums without a name or artist are left out.
#[must_use]
pub fn album_lookups(index: &MusicIndex) -> AlbumLookups {
    let mut lookups = BTreeMap::new();
    for album in index.albums() {
        let artist = index.artists()[album.album_artist_id].name.as_ref();
        if is_unknown_artist(artist) || is_unknown_album(&album.name) {
            continue;
        }
        let genre_missing = album.genre_ids.is_empty();
        let cover_missing = album.cover.is_none();
        let missing = genre_missing || cover_missing || album.year.is_none() || album.mb_release_group_id.is_none();
        let lookup = missing.then(|| AlbumLookup {
            artist: artist.to_string(),
            album: album.name.to_string(),
            genre_missing,
            cover_missing,
        });
        let slot: &mut Option<AlbumLookup> = lookups.entry(album_cache_key(artist, &album.name)).or_default();
        if lookup.is_some() {
            *slot = lookup;
        }
    }
    AlbumLookups { by_key: lookups, complete: !index.is_partial() }
}

/// Candidates of the plain catalog, built without `MusicBrainz` facts.
/// An enriched index hides albums the facts completed, so a damaged
/// facts file would leave them without a candidate.
/// With an incomplete catalog no stored album counts as removed.
#[must_use]
pub fn plain_album_lookups(
    entries: &[MetadataCacheEntry],
    catalog_complete: bool,
    scan_dirs: &[MusicScanDir],
    ignored_articles: &str,
    deezer: &DeezerArtwork,
    overrides: &BTreeMap<String, TrackMetadataOverride>,
) -> AlbumLookups {
    let facts = MusicBrainzFacts::default();
    let images = crate::library::ArtistImages::default();
    let lookups = MusicLookups { deezer, facts: &facts, artist_images: &images };
    let mut index = MusicIndex::build_with_lookups(entries, scan_dirs, ignored_articles, lookups, overrides);
    index.set_partial(!catalog_complete);
    album_lookups(&index)
}

/// The first four digits of an ISO date, when they name a year.
fn year_of(date: &str) -> Option<u32> { date.get(..4)?.parse().ok().filter(|year| *year > 0) }

/// `MusicBrainz` writes genres in lower case, tags mostly do not.
fn genre_title(name: &str) -> String {
    name.split(' ')
        .map(|word| {
            let mut chars = word.chars();
            chars.next().map_or_else(String::new, |first| first.to_uppercase().chain(chars).collect())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn most_used_genre(json: &serde_json::Value) -> Option<String> {
    let genres = json.get("genres")?.as_array()?;
    let count = |genre: &serde_json::Value| genre.get("count").and_then(serde_json::Value::as_i64).unwrap_or(0);
    // `max_by_key` returns the last of equal entries, the answer lists the best first.
    let best = genres.iter().rev().max_by_key(|genre| count(genre))?;
    Some(genre_title(&json_text(best, "name"))).filter(|name| !name.is_empty())
}

/// The release group with this title by this artist, and the artist id.
fn pick_release_group<'a>(
    groups: &'a [serde_json::Value],
    artist: &str,
    album: &str,
) -> Option<(&'a serde_json::Value, String)> {
    let title = normalize_match_text(album);
    groups.iter().filter(|group| normalize_match_text(&json_text(group, "title")) == title).find_map(|group| {
        let credits = group.get("artist-credit")?.as_array()?;
        let credit = credits.iter().find(|credit| {
            artists_match(&json_text(credit, "name"), artist)
                || credit.get("artist").is_some_and(|value| artists_match(&json_text(value, "name"), artist))
        })?;
        Some((group, credit.get("artist").map(|value| json_text(value, "id")).unwrap_or_default()))
    })
}

fn is_archive_host(host: &str) -> bool {
    ["coverartarchive.org", "archive.org"]
        .iter()
        .any(|domain| host == *domain || host.strip_suffix(domain).is_some_and(|rest| rest.ends_with('.')))
}

/// Client of the public `MusicBrainz` and Cover Art Archive APIs.
pub struct MusicBrainzClient {
    http: reqwest::Client,
    image_http: reqwest::Client,
    api_url: String,
    cover_url: String,
    interval: Duration,
    next_slot: Mutex<Instant>,
}

impl MusicBrainzClient {
    /// `image_http` must not follow redirects itself.
    #[must_use]
    pub fn new(http: reqwest::Client, image_http: reqwest::Client) -> Self {
        Self {
            http,
            image_http,
            api_url: "https://musicbrainz.org/ws/2".to_string(),
            cover_url: "https://coverartarchive.org".to_string(),
            interval: REQUEST_INTERVAL,
            next_slot: Mutex::new(Instant::now()),
        }
    }

    async fn get_json(&self, path: &str, query: &[(&str, &str)]) -> Result<serde_json::Value, DeezerError> {
        let slot = {
            let mut next_slot = self.next_slot.lock().await;
            let slot = (*next_slot).max(Instant::now());
            *next_slot = slot + self.interval;
            slot
        };
        sleep_until(slot).await;
        let request = self
            .http
            .get(format!("{}/{path}", self.api_url))
            .header(reqwest::header::USER_AGENT, USER_AGENT)
            .query(&[("fmt", "json")])
            .query(query);
        read_json(request).await
    }

    fn check_cover_url(&self, url: &str) -> Result<(), DeezerError> {
        // Tests serve the covers from the base URL itself.
        if url.strip_prefix(&self.cover_url).is_some_and(|path| path.starts_with('/')) {
            return Ok(());
        }
        let accepted = url::Url::parse(url).is_ok_and(|parsed| {
            matches!(parsed.scheme(), "https" | "http")
                && parsed.host_str().is_some_and(|host| is_archive_host(&host.to_ascii_lowercase()))
        });
        if accepted {
            Ok(())
        } else {
            Err(DeezerError::InvalidImageUrl(url.to_string()))
        }
    }

    /// The facts of one album without its cover.
    async fn album_facts(&self, lookup: &AlbumLookup, now_secs: i64) -> Result<AlbumFacts, DeezerError> {
        let mut facts = AlbumFacts { updated_at: now_secs, ..AlbumFacts::default() };
        let query =
            format!("artist:\"{}\" AND releasegroup:\"{}\"", query_term(&lookup.artist), query_term(&lookup.album));
        let limit = SEARCH_LIMIT.to_string();
        let answer = self.get_json("release-group", &[("query", &query), ("limit", &limit)]).await?;
        let groups = answer.get("release-groups").and_then(serde_json::Value::as_array);
        let Some((group, artist_id)) =
            groups.and_then(|groups| pick_release_group(groups, &lookup.artist, &lookup.album))
        else {
            return Ok(facts);
        };
        let id = json_text(group, "id");
        // The id becomes a part of the next URLs.
        if id.is_empty() || !id.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-') {
            return Ok(facts);
        }
        facts.year = year_of(&json_text(group, "first-release-date"));
        facts.artist_id = Some(artist_id).filter(|id| !id.is_empty());
        if lookup.genre_missing {
            let details = self.get_json(&format!("release-group/{id}"), &[("inc", "genres")]).await?;
            facts.genre = most_used_genre(&details);
        }
        facts.release_group_id = Some(id);
        Ok(facts)
    }

    async fn cover(&self, release_group_id: &str) -> Result<(Vec<u8>, &'static str), DeezerError> {
        let url = format!("{}/release-group/{release_group_id}/front-500", self.cover_url);
        read_image(&self.image_http, &url, &|url| self.check_cover_url(url)).await
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MusicBrainzRunSummary {
    pub looked_up: usize,
    /// Albums with new facts that are stored, which show after an index rebuild.
    pub found: usize,
    pub stopped: bool,
}

/// Looks up the albums without a fresh record. The caller runs one job at a
/// time. `cancelled` is polled between albums. Finished albums stay stored
/// when the run stops, so the next run continues behind them.
pub async fn run_musicbrainz_lookups(
    client: &MusicBrainzClient,
    dir: &Path,
    config: &MusicBrainzConfig,
    albums: AlbumLookups,
    now_secs: i64,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
) -> MusicBrainzRunSummary {
    let mut summary = MusicBrainzRunSummary::default();
    if !config.enabled {
        return summary;
    }
    if let Err(err) = look_up_albums(client, dir, config, albums, now_secs, cancelled, &mut summary).await {
        warn!("MusicBrainz facts in {} could not be stored: {err}", dir.display());
        summary.stopped = true;
    }
    if summary.looked_up > 0 {
        info!("MusicBrainz: {} albums looked up, {} found", summary.looked_up, summary.found);
    }
    summary
}

/// Counts only what reached the disk: a count without a stored record would rebuild the index and
/// look up the same albums again and again.
async fn store_facts(
    path: &Path,
    pending: &mut Vec<(String, AlbumFacts)>,
    found: &mut usize,
    summary: &mut MusicBrainzRunSummary,
) -> io::Result<()> {
    flush(path, pending).await?;
    summary.found += std::mem::take(found);
    Ok(())
}

/// The albums whose stored record names a cover file that is gone from `dir`.
async fn albums_with_lost_cover(
    path: PathBuf,
    dir: PathBuf,
    albums: Vec<(String, AlbumLookup)>,
) -> io::Result<Vec<(String, AlbumLookup)>> {
    blocking(move || {
        if albums.is_empty() || !path.exists() {
            return Ok(Vec::new());
        }
        // One open file for all albums: most of them never had a cover.
        let mut query = BPlusTreeQuery::<String, AlbumFacts>::try_new(&path)?;
        Ok(albums
            .into_iter()
            .filter(|(key, _)| {
                let record = query.query(key).ok().flatten();
                record.and_then(|record| record.cover_file).is_some_and(|file| !dir.join(&file).exists())
            })
            .collect())
    })
    .await
}

async fn look_up_albums(
    client: &MusicBrainzClient,
    dir: &Path,
    config: &MusicBrainzConfig,
    albums: AlbumLookups,
    now_secs: i64,
    cancelled: &(dyn Fn() -> bool + Send + Sync),
    summary: &mut MusicBrainzRunSummary,
) -> io::Result<()> {
    tokio::fs::create_dir_all(dir).await?;
    let path = dir.join(MUSICBRAINZ_ALBUMS_FILE);
    let max_age = i64::from(config.cache_days.max(1)) * DAY_SECS;
    // A fresh record can name a cover file that is gone from disk; the index
    // then counts the album as coverless, so its lookup runs again below.
    let cover_missing_lookups: Vec<(String, AlbumLookup)> = albums
        .by_key
        .iter()
        .filter_map(|(key, lookup)| {
            lookup.as_ref().filter(|lookup| lookup.cover_missing).map(|lookup| (key.clone(), lookup.clone()))
        })
        .collect();
    let tree_path = path.clone();
    let StaleRecords { lookups, gone } =
        blocking(move || take_stale::<AlbumFacts, _>(&tree_path, albums.by_key, now_secs, max_age, albums.complete))
            .await?;
    let mut lookups = lookups;
    let known: HashSet<String> = lookups.iter().map(|(key, _)| key.clone()).collect();
    let lost = albums_with_lost_cover(path.clone(), dir.to_path_buf(), cover_missing_lookups).await?;
    lookups.extend(lost.into_iter().filter(|(key, _)| !known.contains(key)));
    for key in gone {
        for extension in ["jpg", "png"] {
            // Most albums have no cover of ours, so a missing file is normal.
            let _ = tokio::fs::remove_file(dir.join(format!("{}.{extension}", hash16(&key)))).await;
        }
    }
    let mut pending = Vec::new();
    let mut found = 0;
    let mut failures = 0;
    for (key, lookup) in lookups {
        if cancelled() {
            summary.stopped = true;
            break;
        }
        let mut facts = match client.album_facts(&lookup, now_secs).await {
            Ok(facts) => facts,
            Err(err) => {
                failures += 1;
                if err.stops_run() || failures >= MAX_FAILURES_IN_A_ROW {
                    warn!("MusicBrainz lookups stopped: {err}");
                    summary.stopped = true;
                    break;
                }
                continue;
            }
        };
        failures = 0;
        summary.looked_up += 1;
        if let Some(id) = facts.release_group_id.as_deref().filter(|_| lookup.cover_missing) {
            // An album without a cover is common, and a failed download is
            // tried again with the next lookup of the album. A rate limit or
            // server error stops the run instead: this album keeps no fresh
            // record, so the next run asks for its cover again.
            match client.cover(id).await {
                Ok((bytes, extension)) => {
                    let file = format!("{}.{extension}", hash16(&key));
                    write_file_atomic(&dir.join(&file), &bytes).await.map_err(io::Error::other)?;
                    facts.cover_file = Some(file);
                }
                Err(err) if err.stops_run() => {
                    warn!("MusicBrainz cover download stopped the run: {err}");
                    summary.stopped = true;
                    break;
                }
                Err(_) => {}
            }
        }
        if facts.release_group_id.is_some() {
            found += 1;
        }
        let (tree_path, tree_key): (PathBuf, String) = (path.clone(), key.clone());
        let cover_dir = dir.to_path_buf();
        let older = blocking(move || {
            // A lost cover must not come back from the old record, or every run looks the album up again.
            Ok(read_record::<AlbumFacts>(&tree_path, &tree_key).map(|mut older| {
                older.forget_lost_cover(&cover_dir);
                older
            }))
        });
        if let Some(older) = older.await? {
            facts = facts.or(older);
        }
        pending.push((key, facts));
        if pending.len() >= WRITE_INTERVAL {
            store_facts(&path, &mut pending, &mut found, summary).await?;
        }
    }
    store_facts(&path, &mut pending, &mut found, summary).await
}

#[cfg(test)]
mod tests {
    use super::{
        super::deezer::tests::{start_mock, MockServer, REAL_JPEG},
        album_lookups, genre_title, is_archive_host, plain_album_lookups, run_musicbrainz_lookups, store_facts,
        year_of, AlbumFacts, AlbumLookup, MusicBrainzClient, MusicBrainzFacts, MusicBrainzRunSummary, DAY_SECS,
        MUSICBRAINZ_ALBUMS_FILE,
    };
    use crate::library::{
        music_index::MusicCover, DeezerArtwork, MediaMetadata, MetadataCacheEntry, MusicIndex, MusicLookups,
        MusicMetadata, MusicScanDir,
    };
    use shared::model::LibraryContentType;
    use std::{collections::BTreeMap, path::Path, time::Duration};
    use tokio::{sync::Mutex, time::Instant};
    use tuliprox_core::model::MusicBrainzConfig;

    const NOW: i64 = 1_700_000_000;
    const CONFIG: MusicBrainzConfig = MusicBrainzConfig { enabled: true, cache_days: 90 };

    fn client(base: &str) -> MusicBrainzClient {
        let build = || reqwest::Client::builder().no_proxy().redirect(reqwest::redirect::Policy::none()).build();
        MusicBrainzClient {
            http: build().expect("client"),
            image_http: build().expect("image client"),
            api_url: base.to_string(),
            cover_url: base.to_string(),
            interval: Duration::ZERO,
            next_slot: Mutex::new(Instant::now()),
        }
    }

    /// Knows "Album" by "Artist", behind a namesake of another artist.
    async fn server() -> MockServer {
        start_mock(|path: &str, text: &str| {
            if path.starts_with("/release-group/rg-1/front-500") {
                return (200, "image/jpeg", REAL_JPEG.to_vec());
            }
            if !text.to_ascii_lowercase().contains("user-agent: tuliprox/") {
                return (403, "text/plain", Vec::new());
            }
            if path.starts_with("/release-group?") && path.contains("Album") {
                let body = r#"{"release-groups":[
                    {"id":"other","title":"Album","first-release-date":"1970",
                     "artist-credit":[{"name":"Somebody","artist":{"id":"x","name":"Somebody"}}]},
                    {"id":"rg-1","title":"ALBUM","first-release-date":"1994-05-01",
                     "artist-credit":[{"name":"Artist","artist":{"id":"ar-mb","name":"Artist"}}]}]}"#;
                return (200, "application/json", body.as_bytes().to_vec());
            }
            if path.starts_with("/release-group?") {
                return (200, "application/json", br#"{"release-groups":[]}"#.to_vec());
            }
            if path.starts_with("/release-group/rg-1?") {
                let body = r#"{"genres":[{"name":"pop","count":2},{"name":"progressive rock","count":9}]}"#;
                return (200, "application/json", body.as_bytes().to_vec());
            }
            (404, "text/plain", Vec::new())
        })
        .await
    }

    fn load_facts(dir: &Path) -> MusicBrainzFacts { MusicBrainzFacts::load(dir).expect("facts load") }

    fn track(file: &str, metadata: MusicMetadata) -> MetadataCacheEntry {
        MetadataCacheEntry::new(format!("/lib/{file}"), 1, 1, MediaMetadata::Music(metadata))
    }

    fn song(artist: &str, album: &str) -> MusicMetadata {
        MusicMetadata {
            title: "Song".to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            ..MusicMetadata::default()
        }
    }

    fn index(entries: &[MetadataCacheEntry], facts: &MusicBrainzFacts) -> MusicIndex {
        let dir = MusicScanDir {
            path: "/lib".to_string(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        };
        let images = crate::library::ArtistImages::default();
        let lookups = MusicLookups { deezer: &DeezerArtwork::default(), facts, artist_images: &images };
        MusicIndex::build_with_lookups(entries, &[dir], "", lookups, &BTreeMap::new())
    }

    async fn run(server: &MockServer, dir: &Path, index: &MusicIndex, now: i64) -> (usize, usize, bool) {
        let summary =
            run_musicbrainz_lookups(&client(&server.base), dir, &CONFIG, album_lookups(index), now, &|| false).await;
        (summary.looked_up, summary.found, summary.stopped)
    }

    #[tokio::test]
    async fn only_stored_facts_count_as_found() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut summary = MusicBrainzRunSummary::default();
        let record = || vec![("artist album".to_string(), AlbumFacts::default())];

        let missing = dir.path().join("missing").join(MUSICBRAINZ_ALBUMS_FILE);
        store_facts(&missing, &mut record(), &mut 1, &mut summary).await.expect_err("the directory is missing");
        assert_eq!(summary.found, 0);

        let path = dir.path().join(MUSICBRAINZ_ALBUMS_FILE);
        store_facts(&path, &mut record(), &mut 1, &mut summary).await.expect("stored");
        assert_eq!(summary.found, 1);
    }

    #[tokio::test]
    async fn found_facts_fill_the_album_and_keep_its_identity() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = server().await;
        let entries = [
            track("a/1.mp3", song("Artist", "Album")),
            track("b/1.mp3", song("Artist", "Nowhere")),
            track("c/1.mp3", song("Unknown Artist", "Album")),
        ];
        let bare = index(&entries, &MusicBrainzFacts::default());

        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (2, 1, false));
        let filled = index(&entries, &load_facts(dir.path()));
        let (before, after) = (&bare.tracks()[0], &filled.tracks()[0]);
        assert_eq!((&before.id, before.year), (&after.id, None));
        assert_eq!(after.year, Some(1994));
        let (old, album) = (&bare.albums()[before.album_id], &filled.albums()[after.album_id]);
        assert_eq!(old.id, album.id, "the album keeps its id, so ratings and play counts stay");
        assert_eq!(album.year, Some(1994));
        assert_eq!(filled.genres()[album.genre_ids[0]].name.as_ref(), "Progressive Rock");
        assert_eq!((album.mb_release_group_id.as_deref(), album.mb_album_id.as_deref()), (Some("rg-1"), None));
        let artist = &filled.artists()[album.album_artist_id];
        assert_eq!(artist.id, bare.artists()[old.album_artist_id].id);
        assert_eq!(artist.mb_artist_id.as_deref(), Some("ar-mb"));
        let Some(MusicCover::MusicBrainz(file)) = &album.cover else { panic!("cover: {:?}", album.cover) };
        assert_eq!(std::fs::read(dir.path().join(file.as_ref())).expect("cover file"), REAL_JPEG);

        assert_eq!(run(&server, dir.path(), &filled, NOW + 1).await, (0, 0, false), "nothing is asked twice");
        let later = NOW + 90 * DAY_SECS;
        assert_eq!(run(&server, dir.path(), &filled, later).await, (1, 0, false), "only the miss is tried again");
        assert_eq!(load_facts(dir.path()).album("Artist", "Album").and_then(|facts| facts.year), Some(1994));

        let mut removed = index(&entries[1..], &MusicBrainzFacts::default());
        removed.set_partial(true);
        run(&server, dir.path(), &removed, later).await;
        assert!(load_facts(dir.path()).album("Artist", "Album").is_some(), "it may only be unreadable");
        assert!(dir.path().join(file.as_ref()).exists());

        removed.set_partial(false);
        run(&server, dir.path(), &removed, later).await;
        assert_eq!(load_facts(dir.path()).album("Artist", "Album"), None);
        assert!(!dir.path().join(file.as_ref()).exists(), "the cover goes with its album");
        server.stop();
    }

    #[tokio::test]
    async fn plain_catalog_candidates_stay_after_the_facts_are_gone() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = server().await;
        let entries = [track("a/1.mp3", song("Artist", "Album"))];
        let bare = index(&entries, &MusicBrainzFacts::default());
        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (1, 1, false));

        let filled = index(&entries, &load_facts(dir.path()));
        let enriched: Vec<Option<AlbumLookup>> = album_lookups(&filled).by_key.into_values().collect();
        assert_eq!(enriched, vec![None], "the enriched album needs no lookup");

        let scan_dir = MusicScanDir {
            path: "/lib".to_string(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        };
        let lookups = |complete: bool| {
            let dirs = std::slice::from_ref(&scan_dir);
            plain_album_lookups(&entries, complete, dirs, "", &DeezerArtwork::default(), &BTreeMap::new())
        };
        assert!(!lookups(false).complete, "a skipped catalog row is not a removed album");
        let plain = lookups(true);
        assert!(plain.complete);
        let candidates: Vec<Option<AlbumLookup>> = plain.by_key.into_values().collect();
        assert_eq!(
            candidates,
            vec![Some(AlbumLookup {
                artist: "Artist".to_string(),
                album: "Album".to_string(),
                genre_missing: true,
                cover_missing: true,
            })],
            "the plain catalog album is a candidate again"
        );
        server.stop();
    }

    #[test]
    fn a_missing_facts_file_is_no_error_but_a_damaged_one_is() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = MusicBrainzFacts::load(dir.path()).expect("a missing file is no error");
        assert_eq!(missing.album("Artist", "Album"), None);

        std::fs::write(dir.path().join(MUSICBRAINZ_ALBUMS_FILE), b"garbage bytes that are not a database".repeat(64))
            .expect("write a damaged file");
        assert!(MusicBrainzFacts::load(dir.path()).is_err(), "a damaged file must not read as empty facts");
    }

    #[tokio::test]
    async fn a_file_with_a_damaged_part_starts_over() {
        let server = start_mock(|path: &str, _: &str| {
            if path.starts_with("/release-group?") || path == "/release-group" {
                (200, "application/json", br#"{"release-groups":[]}"#.to_vec())
            } else {
                (404, "text/plain", Vec::new())
            }
        })
        .await;
        let dir = tempfile::tempdir().expect("tempdir");
        let entries = [track("a/1.mp3", song("Artist", "Album"))];
        let index = index(&entries, &MusicBrainzFacts::default());
        run(&server, dir.path(), &index, NOW).await;
        assert_eq!(run(&server, dir.path(), &index, NOW + 1).await.0, 0, "the record is fresh");

        let file = dir.path().join(MUSICBRAINZ_ALBUMS_FILE);
        let mut bytes = std::fs::read(&file).expect("read the file");
        // Only the header page stays intact, so opening works and reading fails.
        let half = 4096.min(bytes.len() / 2);
        bytes[half..].fill(0xff);
        std::fs::write(&file, bytes).expect("damage the file");
        assert!(MusicBrainzFacts::load(dir.path()).is_err());

        assert_eq!(run(&server, dir.path(), &index, NOW + 2).await.0, 1, "the album is looked up again");
        assert!(MusicBrainzFacts::load(dir.path()).is_ok());
        server.stop();
    }

    #[test]
    fn facts_never_replace_tags() {
        let tagged = MusicMetadata {
            year: Some(2001),
            genre: Some("Jazz".to_string()),
            mb_release_group_id: Some("own".to_string()),
            ..song("Artist", "Album")
        };
        let facts = AlbumFacts {
            release_group_id: Some("rg-1".to_string()),
            year: Some(1994),
            genre: Some("Pop".to_string()),
            ..AlbumFacts::default()
        };
        let index = index(&[track("a/1.mp3", tagged)], &MusicBrainzFacts::with_album("Artist", "Album", facts));
        let album = &index.albums()[0];
        assert_eq!((album.year, album.mb_release_group_id.as_deref()), (Some(2001), Some("own")));
        assert_eq!(index.genres().iter().map(|genre| genre.name.as_ref()).collect::<Vec<_>>(), ["Jazz"]);
    }

    #[tokio::test]
    async fn a_busy_server_stops_the_run_and_records_no_miss() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|_: &str, _: &str| (503, "text/plain", Vec::new())).await;
        let entries = [track("a/1.mp3", song("Artist", "Album")), track("b/1.mp3", song("Artist", "Other"))];
        let index = index(&entries, &MusicBrainzFacts::default());
        assert_eq!(run(&server, dir.path(), &index, NOW).await, (0, 0, true));
        assert_eq!(server.count("/release-group"), 1);
        assert_eq!(load_facts(dir.path()).album("Artist", "Album"), None);
        server.stop();
    }

    #[tokio::test]
    async fn a_refresh_without_an_answer_keeps_the_older_facts() {
        let old =
            AlbumFacts { updated_at: 1, year: Some(1994), cover_file: Some("a.jpg".into()), ..Default::default() };
        let new = AlbumFacts { updated_at: 2, genre: Some("Pop".into()), ..AlbumFacts::default() };
        let merged = new.or(old);
        assert_eq!((merged.updated_at, merged.year, merged.genre.as_deref()), (2, Some(1994), Some("Pop")));
        assert_eq!(merged.cover_file.as_deref(), Some("a.jpg"));
    }

    #[tokio::test]
    async fn a_cover_file_that_disappeared_is_not_announced_and_is_looked_up_again() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = server().await;
        let entries = [track("a/1.mp3", song("Artist", "Album"))];
        let bare = index(&entries, &MusicBrainzFacts::default());
        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (1, 1, false));

        let filled = index(&entries, &load_facts(dir.path()));
        let album = &filled.albums()[0];
        let Some(MusicCover::MusicBrainz(file)) = &album.cover else { panic!("cover: {:?}", album.cover) };
        let cover_file = file.to_string();
        std::fs::remove_file(dir.path().join(&cover_file)).expect("remove the cover file");

        let facts = load_facts(dir.path());
        let stored = facts.album("Artist", "Album").expect("the record stays");
        assert_eq!(stored.cover_file, None, "the missing file is no longer announced");
        assert_eq!(stored.year, Some(1994));

        let rebuilt = index(&entries, &facts);
        assert_eq!(rebuilt.albums()[0].cover, None);
        let lookups = album_lookups(&rebuilt);
        let summary =
            run_musicbrainz_lookups(&client(&server.base), dir.path(), &CONFIG, lookups, NOW + 1, &|| false).await;
        assert_eq!((summary.looked_up, summary.found, summary.stopped), (1, 1, false), "the cover is fetched again");
        assert!(dir.path().join(&cover_file).exists(), "the cover file is back on disk");
        server.stop();
    }

    #[tokio::test]
    async fn a_lost_cover_the_archive_no_longer_has_is_looked_up_only_once() {
        let dir = tempfile::tempdir().expect("tempdir");
        let first = server().await;
        let entries = [track("a/1.mp3", song("Artist", "Album"))];
        assert_eq!(run(&first, dir.path(), &index(&entries, &MusicBrainzFacts::default()), NOW).await, (1, 1, false));
        first.stop();
        let file = load_facts(dir.path()).album("Artist", "Album").and_then(|facts| facts.cover_file.clone());
        std::fs::remove_file(dir.path().join(file.expect("a stored cover"))).expect("remove the cover file");

        let second = start_mock(|path: &str, _: &str| {
            if path.starts_with("/release-group?") {
                let body = r#"{"release-groups":[{"id":"rg-1","title":"ALBUM","artist-credit":[{"name":"Artist","artist":{"id":"ar-mb","name":"Artist"}}]}]}"#;
                return (200, "application/json", body.as_bytes().to_vec());
            }
            (404, "text/plain", Vec::new())
        })
        .await;
        let looked_up = |now| {
            let lookups = album_lookups(&index(&entries, &load_facts(dir.path())));
            let (client, dir) = (client(&second.base), dir.path());
            async move { run_musicbrainz_lookups(&client, dir, &CONFIG, lookups, now, &|| false).await.looked_up }
        };
        assert_eq!(looked_up(NOW + 1).await, 1);
        assert_eq!(looked_up(NOW + 2).await, 0, "the fresh record without a cover counts");
        second.stop();
    }

    #[tokio::test]
    async fn a_rate_limited_cover_stops_the_run_without_marking_the_album() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, text: &str| {
            if path.starts_with("/release-group/rg-1/front-500") {
                return (429, "text/plain", Vec::new());
            }
            if !text.to_ascii_lowercase().contains("user-agent: tuliprox/") {
                return (403, "text/plain", Vec::new());
            }
            if path.starts_with("/release-group?") && path.contains("Album") {
                let body = r#"{"release-groups":[{"id":"rg-1","title":"ALBUM","first-release-date":"1994-05-01","artist-credit":[{"name":"Artist","artist":{"id":"ar-mb","name":"Artist"}}]}]}"#;
                return (200, "application/json", body.as_bytes().to_vec());
            }
            if path.starts_with("/release-group/rg-1?") {
                let body = r#"{"genres":[{"name":"pop","count":2}]}"#;
                return (200, "application/json", body.as_bytes().to_vec());
            }
            (404, "text/plain", Vec::new())
        })
        .await;
        let entries = [track("a/1.mp3", song("Artist", "Album")), track("b/1.mp3", song("Artist", "Other"))];
        let bare = index(&entries, &MusicBrainzFacts::default());
        assert_eq!(run(&server, dir.path(), &bare, NOW).await, (1, 0, true));
        assert_eq!(server.count("/release-group/rg-1/front-500"), 1);
        assert_eq!(load_facts(dir.path()).album("Artist", "Album"), None, "no record marks the cover missing");
        server.stop();
    }

    #[test]
    fn small_parsers_take_odd_values() {
        assert_eq!(
            [year_of("1994-05"), year_of(""), year_of("0000"), year_of("\u{e4}bcd")],
            [Some(1994), None, None, None]
        );
        assert_eq!(genre_title("drum and bass"), "Drum And Bass");
        assert!(is_archive_host("ia800.us.archive.org") && is_archive_host("coverartarchive.org"));
        assert!(!is_archive_host("evilarchive.org") && !is_archive_host("archive.org.evil.example"));
    }
}
