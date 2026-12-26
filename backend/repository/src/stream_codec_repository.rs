//! Codecs seen in live streams of an input, kept per input so the web player can skip a member on the next start.

use crate::{build_input_storage_path, BPlusTree, BPlusTreeQuery};
use log::{debug, warn};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap},
    io,
    path::{Path, PathBuf},
    sync::Arc,
};
use tuliprox_core::{model::AppConfig, utils::file_exists_async};

const STREAM_CODECS_FILE: &str = "stream_codecs.db";
const DAY_SECS: u64 = 24 * 60 * 60;
const MAX_AGE_SECS: u64 = 7 * DAY_SECS;

/// Codecs seen in one live channel. The B+Tree stores values by position, so new fields go to the end.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedCodecs {
    pub video: Vec<String>,
    pub audio: Vec<String>,
    pub seen_at: u64,
}

/// The file of one input: `input_<name>/stream_codecs.db` below the storage directory.
#[must_use]
pub fn stream_codecs_file_path(storage_dir: &str, input_name: &str) -> PathBuf {
    build_input_storage_path(input_name, storage_dir).join(STREAM_CODECS_FILE)
}

fn counts(entry: &ObservedCodecs, now: u64) -> bool {
    (entry.seen_at <= now && now <= entry.seen_at.saturating_add(MAX_AGE_SECS))
        && (!entry.video.is_empty() || !entry.audio.is_empty())
}

fn expired(entry: &ObservedCodecs, now: u64) -> bool {
    entry.seen_at > now || now > entry.seen_at.saturating_add(MAX_AGE_SECS)
}

/// Whether the same codecs are written again: after a day, or when a wrong clock noted them in the future.
fn needs_refresh(seen_at: u64, now: u64) -> bool { seen_at > now || now > seen_at.saturating_add(DAY_SECS) }

fn normalized(names: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        let name = name.trim().to_ascii_lowercase();
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// The stored codecs of `keys` of one input that still count at `now`. A missing or damaged file reads as empty
/// and is not created by reading. Nothing is kept in memory between calls.
pub async fn load_stream_codecs(
    app_config: &Arc<AppConfig>,
    input_name: &str,
    keys: &[String],
    now: u64,
) -> HashMap<String, ObservedCodecs> {
    if keys.is_empty() {
        return HashMap::new();
    }
    let path = {
        let config = app_config.config.load();
        stream_codecs_file_path(&config.storage_dir, input_name)
    };
    if !file_exists_async(&path).await {
        return HashMap::new();
    }
    let file_lock = app_config.file_locks.read_lock(&path).await;
    let keys = keys.to_vec();
    let blocking_path = path.clone();
    match tokio::task::spawn_blocking(move || {
        let _file_lock = file_lock;
        load_sync(&blocking_path, &keys, now)
    })
    .await
    {
        Ok(found) => found,
        Err(err) => {
            warn!("Stream codec read of {} failed: {err}", path.display());
            HashMap::new()
        }
    }
}

fn load_sync(path: &Path, keys: &[String], now: u64) -> HashMap<String, ObservedCodecs> {
    let mut query = match BPlusTreeQuery::<String, ObservedCodecs>::try_new(path) {
        Ok(query) => query,
        Err(err) => {
            debug!("Stream codecs in {} are unreadable and count as empty: {err}", path.display());
            return HashMap::new();
        }
    };
    let mut found = HashMap::with_capacity(keys.len());
    for key in keys {
        match query.query(key) {
            Ok(Some(entry)) if counts(&entry, now) => {
                found.insert(key.clone(), entry);
            }
            Ok(_) => {}
            Err(err) => {
                debug!("Stream codecs in {} are unreadable and count as empty: {err}", path.display());
                return HashMap::new();
            }
        }
    }
    found
}

/// Remembers the codecs of one live channel under its provider stream id. Nothing is written for the same codecs
/// within a day; a write also removes entries that no longer count. An entry without any codec is never written.
pub async fn store_stream_codecs(
    app_config: &Arc<AppConfig>,
    input_name: &str,
    key: &str,
    video: Vec<String>,
    audio: Vec<String>,
    now: u64,
) {
    let key = key.trim().to_string();
    let video = normalized(&video);
    let audio = normalized(&audio);
    if key.is_empty() || (video.is_empty() && audio.is_empty()) {
        return;
    }
    // Most starts find their codecs noted already and need no write lock.
    let known = load_stream_codecs(app_config, input_name, std::slice::from_ref(&key), now).await;
    if known
        .get(&key)
        .is_some_and(|entry| entry.video == video && entry.audio == audio && !needs_refresh(entry.seen_at, now))
    {
        return;
    }
    let path = {
        let config = app_config.config.load();
        stream_codecs_file_path(&config.storage_dir, input_name)
    };
    let file_lock = app_config.file_locks.write_lock(&path).await;
    let blocking_path = path.clone();
    let stored = tokio::task::spawn_blocking(move || {
        let _file_lock = file_lock;
        store_sync(&blocking_path, &key, video, audio, now)
    })
    .await;
    match stored {
        Ok(Ok(_)) => {}
        Ok(Err(err)) => warn!("Stream codecs in {} could not be stored: {err}", path.display()),
        Err(err) => warn!("Stream codec write of {} failed: {err}", path.display()),
    }
}

fn store_sync(path: &Path, key: &str, video: Vec<String>, audio: Vec<String>, now: u64) -> io::Result<bool> {
    let (mut entries, damaged) = load_entries(path);
    let existing = entries.get(key);
    let needs_write = damaged
        || existing
            .is_none_or(|entry| entry.video != video || entry.audio != audio || needs_refresh(entry.seen_at, now));
    if !needs_write {
        return Ok(false);
    }
    entries.retain(|stored_key, entry| {
        stored_key == key || !(expired(entry, now) || (entry.video.is_empty() && entry.audio.is_empty()))
    });
    entries.insert(key.to_string(), ObservedCodecs { video, audio, seen_at: now });
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tree = BPlusTree::<String, ObservedCodecs>::new();
    for (stored_key, entry) in entries {
        tree.insert(stored_key, entry);
    }
    tree.store(path)?;
    Ok(true)
}

fn load_entries(path: &Path) -> (BTreeMap<String, ObservedCodecs>, bool) {
    if !path.exists() {
        return (BTreeMap::new(), false);
    }
    match BPlusTree::<String, ObservedCodecs>::load(path) {
        Ok(tree) => (tree.iter().map(|(key, entry)| (key.clone(), entry.clone())).collect(), false),
        Err(err) => {
            debug!("Stream codecs in {} are unreadable and count as empty: {err}", path.display());
            (BTreeMap::new(), true)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{load_stream_codecs, store_stream_codecs, stream_codecs_file_path, ObservedCodecs};
    use crate::test_config::app_config_in;
    use std::sync::Arc;

    const NOW: u64 = 1_700_000_000;
    const DAY: u64 = 24 * 60 * 60;

    fn codecs(video: &[&str], audio: &[&str], seen_at: u64) -> ObservedCodecs {
        ObservedCodecs {
            video: video.iter().map(ToString::to_string).collect(),
            audio: audio.iter().map(ToString::to_string).collect(),
            seen_at,
        }
    }

    #[tokio::test]
    async fn stored_codecs_round_trip_under_the_input_file() {
        let temp = tempfile::tempdir().expect("temp dir");
        let app_config = app_config_in(temp.path());
        store_stream_codecs(&app_config, "solis", "1", vec!["hevc".into()], vec!["aac".into()], NOW).await;

        let path = stream_codecs_file_path(&temp.path().to_string_lossy(), "solis");
        assert_eq!(path, temp.path().join("input_solis").join("stream_codecs.db"));
        assert!(path.is_file());

        let found = load_stream_codecs(&app_config, "solis", &["1".into(), "2".into()], NOW).await;
        assert_eq!(found.len(), 1);
        assert_eq!(found.get("1"), Some(&codecs(&["hevc"], &["aac"], NOW)));
    }

    #[tokio::test]
    async fn an_entry_counts_at_exactly_seven_days_and_no_longer_after() {
        let temp = tempfile::tempdir().expect("temp dir");
        let app_config = app_config_in(temp.path());
        store_stream_codecs(&app_config, "solis", "1", vec!["hevc".into()], Vec::new(), NOW).await;

        let at_limit = load_stream_codecs(&app_config, "solis", &["1".into()], NOW + 7 * DAY).await;
        assert_eq!(at_limit.get("1"), Some(&codecs(&["hevc"], &[], NOW)));
        assert!(load_stream_codecs(&app_config, "solis", &["1".into()], NOW + 7 * DAY + 1).await.is_empty());
        assert!(
            load_stream_codecs(&app_config, "solis", &["1".into()], NOW - 1).await.is_empty(),
            "not from the future"
        );
    }

    #[tokio::test]
    async fn the_same_codecs_are_not_written_again_within_a_day() {
        let temp = tempfile::tempdir().expect("temp dir");
        let app_config = app_config_in(temp.path());
        store_stream_codecs(&app_config, "solis", "1", vec!["hevc".into()], vec!["aac".into()], NOW).await;
        store_stream_codecs(&app_config, "solis", "1", vec!["HEVC".into()], vec!["aac".into()], NOW + 3600).await;

        let found = load_stream_codecs(&app_config, "solis", &["1".into()], NOW + 3600).await;
        assert_eq!(found.get("1"), Some(&codecs(&["hevc"], &["aac"], NOW)), "the first write stands");

        store_stream_codecs(&app_config, "solis", "1", vec!["hevc".into()], vec!["aac".into()], NOW + DAY + 1).await;
        let refreshed = load_stream_codecs(&app_config, "solis", &["1".into()], NOW + DAY + 1).await;
        assert_eq!(
            refreshed.get("1"),
            Some(&codecs(&["hevc"], &["aac"], NOW + DAY + 1)),
            "after a day it is refreshed"
        );
    }

    #[tokio::test]
    async fn an_entry_from_the_future_is_written_again() {
        let temp = tempfile::tempdir().expect("temp dir");
        let app_config = app_config_in(temp.path());
        store_stream_codecs(&app_config, "solis", "1", vec!["hevc".into()], Vec::new(), NOW + DAY).await;
        store_stream_codecs(&app_config, "solis", "1", vec!["hevc".into()], Vec::new(), NOW).await;

        let found = load_stream_codecs(&app_config, "solis", &["1".into()], NOW).await;
        assert_eq!(found.get("1"), Some(&codecs(&["hevc"], &[], NOW)));
    }

    #[tokio::test]
    async fn changed_codecs_are_written_at_once() {
        let temp = tempfile::tempdir().expect("temp dir");
        let app_config = app_config_in(temp.path());
        store_stream_codecs(&app_config, "solis", "1", vec!["hevc".into()], vec!["aac".into()], NOW).await;
        store_stream_codecs(&app_config, "solis", "1", vec!["h264".into()], vec!["ac3".into()], NOW + 60).await;

        let found = load_stream_codecs(&app_config, "solis", &["1".into()], NOW + 60).await;
        assert_eq!(found.get("1"), Some(&codecs(&["h264"], &["ac3"], NOW + 60)));
    }

    #[tokio::test]
    async fn a_write_removes_expired_entries_but_a_skipped_write_keeps_them() {
        let temp = tempfile::tempdir().expect("temp dir");
        let app_config = app_config_in(temp.path());
        let later = NOW + 8 * DAY;
        // Hand-built file: an entry that is expired at `later` next to a fresh one.
        let path = stream_codecs_file_path(&temp.path().to_string_lossy(), "solis");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("parent dir");
        let mut tree = crate::BPlusTree::<String, ObservedCodecs>::new();
        tree.insert("old".to_string(), codecs(&["hevc"], &[], NOW));
        tree.insert("new".to_string(), codecs(&["h264"], &[], later));
        tree.store(&path).expect("seed file");

        store_stream_codecs(&app_config, "solis", "new", vec!["h264".into()], Vec::new(), later + 60).await;
        assert_eq!(
            load_stream_codecs(&app_config, "solis", &["old".into()], NOW).await.get("old"),
            Some(&codecs(&["hevc"], &[], NOW)),
            "no write happened, so nothing was removed"
        );

        store_stream_codecs(&app_config, "solis", "new", vec!["hevc".into()], Vec::new(), later + 120).await;
        assert!(
            load_stream_codecs(&app_config, "solis", &["old".into()], NOW).await.is_empty(),
            "the write of changed codecs removed the expired entry"
        );
    }

    #[tokio::test]
    async fn reading_a_missing_file_creates_nothing_and_an_entry_needs_a_codec() {
        let temp = tempfile::tempdir().expect("temp dir");
        let app_config = app_config_in(temp.path());
        assert!(load_stream_codecs(&app_config, "solis", &["1".into()], NOW).await.is_empty());
        let path = stream_codecs_file_path(&temp.path().to_string_lossy(), "solis");
        assert!(!path.exists());
        assert!(!path.parent().expect("parent").exists());

        store_stream_codecs(&app_config, "solis", "1", Vec::new(), Vec::new(), NOW).await;
        store_stream_codecs(&app_config, "solis", " ", vec!["hevc".into()], Vec::new(), NOW).await;
        assert!(!path.exists(), "nothing usable was stored");
        assert!(load_stream_codecs(&app_config, "solis", &["1".into()], NOW).await.is_empty());
    }

    #[tokio::test]
    async fn a_damaged_file_reads_as_empty_and_a_write_replaces_it() {
        let temp = tempfile::tempdir().expect("temp dir");
        let app_config = Arc::clone(&app_config_in(temp.path()));
        let path = stream_codecs_file_path(&temp.path().to_string_lossy(), "solis");
        std::fs::create_dir_all(path.parent().expect("parent")).expect("parent dir");
        std::fs::write(&path, b"not a stream codec database").expect("damaged file");

        assert!(load_stream_codecs(&app_config, "solis", &["1".into()], NOW).await.is_empty());

        store_stream_codecs(&app_config, "solis", "1", vec!["hevc".into()], vec!["aac".into()], NOW).await;
        let found = load_stream_codecs(&app_config, "solis", &["1".into()], NOW).await;
        assert_eq!(found.get("1"), Some(&codecs(&["hevc"], &["aac"], NOW)));
    }
}
