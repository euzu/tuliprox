//! Similar artists and top titles per library artist.
//!
//! The records live in a B+Tree file next to the artwork cache and are read
//! per request, so nothing of them stays in memory. Only the background job
//! writes them, under the run lock of the service.

use super::{
    artists_match, is_unknown_artist, json_text, normalize_match_text, DeezerClient, DeezerError, DeezerService,
    DAY_SECS,
};
use crate::library::lookup_store::{
    blocking, flush, read_record, take_stale, LookupRecord, MAX_FAILURES_IN_A_ROW, WRITE_INTERVAL,
};
use log::{info, warn};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, io, path::Path};
use tuliprox_core::model::DeezerConfig;

/// File name of the records inside the Deezer directory.
pub const DEEZER_RELATIONS_FILE: &str = "relations.db";
const RELATED_LIMIT: usize = 50;
const VARIOUS_ARTISTS: &str = "various artists";

/// What Deezer knows about one artist. Empty lists record a miss.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtistRelations {
    pub updated_at: i64,
    /// Artist names, most similar first.
    pub similar: Vec<String>,
    /// Song titles, most popular first.
    pub top_titles: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RelationsRunSummary {
    pub looked_up: usize,
    pub stopped: bool,
}

/// Reads the stored relations of one artist. Blocking.
#[must_use]
pub fn read_artist_relations(dir: &Path, artist: &str) -> Option<ArtistRelations> {
    read_record(&dir.join(DEEZER_RELATIONS_FILE), &normalize_match_text(artist))
}

impl LookupRecord for ArtistRelations {
    fn updated_at(&self) -> i64 { self.updated_at }
}

fn listed(json: &serde_json::Value, key: &str) -> Vec<String> {
    json.get("data")
        .and_then(serde_json::Value::as_array)
        .map(|items| {
            items.iter().map(|item| json_text(item, key)).filter(|text| !text.is_empty()).take(RELATED_LIMIT).collect()
        })
        .unwrap_or_default()
}

impl DeezerClient {
    /// Similar artists and top titles of the artist with exactly this name.
    /// Without such an artist both lists are empty.
    async fn artist_relations(&self, artist: &str, now_secs: i64) -> Result<ArtistRelations, DeezerError> {
        let hits = self.search_artist(artist).await?;
        let Some(id) = hits.iter().find(|hit| hit.id != 0 && artists_match(&hit.name, artist)).map(|hit| hit.id) else {
            return Ok(ArtistRelations { updated_at: now_secs, ..ArtistRelations::default() });
        };
        let related = self.get_json_at(&format!("artist/{id}/related?limit={RELATED_LIMIT}"), None).await?;
        let top = self.get_json_at(&format!("artist/{id}/top?limit={RELATED_LIMIT}"), None).await?;
        Ok(ArtistRelations {
            updated_at: now_secs,
            similar: listed(&related, "name"),
            top_titles: listed(&top, "title_short"),
        })
    }
}

impl DeezerService {
    /// Looks up the relations of every artist without a fresh record.
    /// `cancelled` is polled between artists. Finished artists stay stored
    /// when the run stops, so the next run continues behind them. `drop_gone`
    /// removes the records of artists that are not in `artists`.
    pub async fn run_relations(
        &self,
        config: &DeezerConfig,
        artists: impl IntoIterator<Item = String>,
        now_secs: i64,
        drop_gone: bool,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
    ) -> RelationsRunSummary {
        let mut summary = RelationsRunSummary::default();
        if !config.enabled || !config.similar_artists {
            return summary;
        }
        let wanted: BTreeMap<String, Option<String>> = artists
            .into_iter()
            .filter(|name| !is_unknown_artist(name))
            .map(|name| (normalize_match_text(&name), name))
            .filter(|(key, _)| !key.is_empty() && key != VARIOUS_ARTISTS)
            .map(|(key, name)| (key, Some(name)))
            .collect();
        let Ok(_guard) = self.run_lock.try_lock() else {
            summary.stopped = true;
            return summary;
        };
        if let Err(err) = self.look_up_relations(config, wanted, now_secs, drop_gone, cancelled, &mut summary).await {
            warn!("Artist relations in {} could not be stored: {err}", self.dir.display());
            summary.stopped = true;
        }
        if summary.looked_up > 0 {
            info!("Deezer artist relations: {} artists looked up", summary.looked_up);
        }
        summary
    }

    async fn look_up_relations(
        &self,
        config: &DeezerConfig,
        wanted: BTreeMap<String, Option<String>>,
        now_secs: i64,
        drop_gone: bool,
        cancelled: &(dyn Fn() -> bool + Send + Sync),
        summary: &mut RelationsRunSummary,
    ) -> io::Result<()> {
        tokio::fs::create_dir_all(&self.dir).await?;
        let max_age = i64::from(config.cache_days.max(1)) * DAY_SECS;
        let path = self.dir.join(DEEZER_RELATIONS_FILE);
        let tree_path = path.clone();
        let stale =
            blocking(move || take_stale::<ArtistRelations, _>(&tree_path, wanted, now_secs, max_age, drop_gone))
                .await?
                .lookups;
        let mut pending = Vec::new();
        let mut failures = 0;
        for (key, artist) in stale {
            if cancelled() {
                summary.stopped = true;
                break;
            }
            match self.client.artist_relations(&artist, now_secs).await {
                Ok(relations) => {
                    failures = 0;
                    summary.looked_up += 1;
                    pending.push((key, relations));
                    if pending.len() >= WRITE_INTERVAL {
                        flush(&path, &mut pending).await?;
                    }
                }
                Err(err) => {
                    failures += 1;
                    if err.stops_run() || failures >= MAX_FAILURES_IN_A_ROW {
                        warn!("Deezer artist relations stopped: {err}");
                        summary.stopped = true;
                        break;
                    }
                }
            }
        }
        flush(&path, &mut pending).await
    }
}

#[cfg(test)]
mod tests {
    use super::{
        super::tests::{enabled_config, start_mock, test_client, MockServer},
        read_artist_relations, ArtistRelations, DeezerConfig, DeezerService, DAY_SECS, DEEZER_RELATIONS_FILE,
    };

    const NOW: i64 = 1_700_000_000;

    fn config() -> DeezerConfig { DeezerConfig { similar_artists: true, ..enabled_config() } }

    fn names(names: &[&str]) -> Vec<String> { names.iter().map(ToString::to_string).collect() }

    async fn relations_server() -> MockServer {
        start_mock(|path: &str, _text: &str| {
            let body = if path.starts_with("/search/artist") {
                r#"{"data":[{"id":7,"name":"Nilufer Tribute"},{"id":9,"name":"Nilüfer"}]}"#
            } else if path.starts_with("/artist/9/related") {
                r#"{"data":[{"name":"Sezen Aksu"},{"name":""},{"name":"Ajda Pekkan"}]}"#
            } else if path.starts_with("/artist/9/top") {
                r#"{"data":[{"title":"Song (Remastered)","title_short":"Song"}]}"#
            } else {
                return (404, "text/plain", Vec::new());
            };
            (200, "application/json", body.as_bytes().to_vec())
        })
        .await
    }

    #[tokio::test]
    async fn relations_are_stored_kept_fresh_and_dropped_with_the_artist() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = relations_server().await;
        let service = DeezerService::new(test_client(&server.base), dir.path().to_path_buf());
        let artists = names(&["Nilufer", "NILUFER", "Unknown Artist", "Various Artists"]);

        let first = service.run_relations(&config(), artists.clone(), NOW, true, &|| false).await;
        assert_eq!((first.looked_up, first.stopped), (1, false));
        assert_eq!(
            read_artist_relations(dir.path(), "nilüfer"),
            Some(ArtistRelations {
                updated_at: NOW,
                similar: names(&["Sezen Aksu", "Ajda Pekkan"]),
                top_titles: names(&["Song"]),
            })
        );

        let fresh = service.run_relations(&config(), artists.clone(), NOW + 29 * DAY_SECS, true, &|| false).await;
        assert_eq!(fresh.looked_up, 0);
        let expired = service.run_relations(&config(), artists, NOW + 30 * DAY_SECS, true, &|| false).await;
        assert_eq!(expired.looked_up, 1);

        service.run_relations(&config(), Vec::new(), NOW, false, &|| false).await;
        assert!(read_artist_relations(dir.path(), "Nilufer").is_some());
        service.run_relations(&config(), Vec::new(), NOW, true, &|| false).await;
        assert_eq!(read_artist_relations(dir.path(), "Nilufer"), None);
        server.stop();
    }

    #[tokio::test]
    async fn an_artist_without_an_exact_match_is_a_stored_miss() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = relations_server().await;
        let service = DeezerService::new(test_client(&server.base), dir.path().to_path_buf());
        service.run_relations(&config(), names(&["Nobody"]), NOW, true, &|| false).await;
        assert_eq!(
            read_artist_relations(dir.path(), "Nobody"),
            Some(ArtistRelations { updated_at: NOW, ..ArtistRelations::default() })
        );
        assert_eq!(server.count("/related"), 0);
        server.stop();
    }

    #[tokio::test]
    async fn nothing_is_requested_while_the_switch_is_off() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = relations_server().await;
        let service = DeezerService::new(test_client(&server.base), dir.path().to_path_buf());
        service.run_relations(&enabled_config(), names(&["Nilufer"]), NOW, true, &|| false).await;
        assert_eq!(server.count("/"), 0);
        assert!(!dir.path().join(DEEZER_RELATIONS_FILE).exists());
        server.stop();
    }

    #[tokio::test]
    async fn a_quota_answer_stops_the_run_and_keeps_the_finished_artists() {
        let dir = tempfile::tempdir().expect("tempdir");
        let server = start_mock(|path: &str, _text: &str| {
            if path.contains("Alpha") {
                (200, "application/json", br#"{"data":[]}"#.to_vec())
            } else {
                (200, "application/json", br#"{"error":{"code":4}}"#.to_vec())
            }
        })
        .await;
        let service = DeezerService::new(test_client(&server.base), dir.path().to_path_buf());
        let summary = service.run_relations(&config(), names(&["Alpha", "Beta", "Gamma"]), NOW, true, &|| false).await;
        assert_eq!((summary.looked_up, summary.stopped), (1, true));
        assert!(read_artist_relations(dir.path(), "Alpha").is_some());
        assert!(read_artist_relations(dir.path(), "Beta").is_none());
        assert_eq!(server.count("Gamma"), 0);
        server.stop();
    }

    #[tokio::test]
    async fn a_damaged_file_is_rebuilt() {
        let dir = tempfile::tempdir().expect("tempdir");
        std::fs::write(dir.path().join(DEEZER_RELATIONS_FILE), b"damaged").expect("write");
        assert_eq!(read_artist_relations(dir.path(), "Nilufer"), None);
        let server = relations_server().await;
        let service = DeezerService::new(test_client(&server.base), dir.path().to_path_buf());
        let summary = service.run_relations(&config(), names(&["Nilufer"]), NOW, true, &|| false).await;
        assert_eq!((summary.looked_up, summary.stopped), (1, false));
        assert!(read_artist_relations(dir.path(), "Nilufer").is_some());
        server.stop();
    }
}
