use super::*;

#[test]
fn limit_helpers_accept_the_boundary_and_reject_past_it() {
    assert!(ensure_playlist_room(199).is_ok());
    assert!(ensure_playlist_room(200).is_err());
    assert!(ensure_playlist_entries(5000).is_ok());
    assert!(ensure_playlist_entries(5001).is_err());
    assert!(ensure_queue_entries(5000).is_ok());
    assert!(ensure_queue_entries(5001).is_err());
    assert!(ensure_bookmark_room(999).is_ok());
    assert!(ensure_bookmark_room(1000).is_err());
    assert!(ensure_starred_room(49_999).is_ok());
    assert!(ensure_starred_room(50_000).is_err());
    assert!(ensure_rating_room(49_999).is_ok());
    assert!(ensure_rating_room(50_000).is_err());
    assert!(ensure_play_room(49_999).is_ok());
    assert!(ensure_play_room(50_000).is_err());
    assert!(ensure_name_len(&"x".repeat(256)).is_ok());
    assert!(ensure_name_len(&"x".repeat(257)).is_err());
    assert!(ensure_comment_len(&"x".repeat(1024)).is_ok());
    assert!(ensure_comment_len(&"x".repeat(1025)).is_err());
}

#[test]
fn recent_plays_serialize_as_compact_arrays() {
    let mut data = UserStateData { username: "alice".to_string(), ..UserStateData::default() };
    data.record_recent_play("song-1", 1000);
    let encoded = serde_json::to_string(&data).expect("state json");
    assert!(encoded.contains("\"recent_plays\":[[\"song-1\",1000]]"), "compact arrays: {encoded}");
}

#[test]
fn backdated_plays_sort_by_time_before_trimming() {
    let mut data = UserStateData::default();
    data.record_recent_play("b", 2000);
    data.record_recent_play("a", 1000);
    assert_eq!(data.recent_plays, [("a".to_string(), 1000), ("b".to_string(), 2000)]);
    let mut capped = UserStateData::default();
    for index in 0..1500_i64 {
        capped.record_recent_play(&format!("track-{index}"), index + 1000);
    }
    capped.record_recent_play("backdated", 1);
    assert_eq!(capped.recent_plays.len(), 1500);
    assert_eq!(capped.recent_plays.first(), Some(&("track-0".to_string(), 1000)));
    assert_eq!(capped.recent_plays.last(), Some(&("track-1499".to_string(), 2499)));
    assert!(!capped.recent_plays.iter().any(|(id, _)| id == "backdated"));
}

#[test]
fn scrobble_batch_limit_rejects_only_over_the_limit() {
    assert_eq!(ensure_scrobble_batch(0), Ok(()));
    assert_eq!(ensure_scrobble_batch(500), Ok(()));
    match ensure_scrobble_batch(501) {
        Err(UserStateError::Limit(message)) => {
            assert_eq!(message, "scrobble batch limit of 500 entries exceeded");
        }
        other => panic!("501 entries must fail with the limit error, got {other:?}"),
    }
}

#[test]
fn recent_plays_batch_sorts_once_and_keeps_playback_pairing() {
    let mut data = UserStateData::default();
    data.record_recent_play("seed", 500);
    data.record_recent_plays(
        &[("b".to_string(), 2000), ("a".to_string(), 1000), ("c".to_string(), 2000)],
        "pb-1",
        true,
    );
    assert_eq!(
        data.recent_plays,
        [("seed".to_string(), 500), ("a".to_string(), 1000), ("b".to_string(), 2000), ("c".to_string(), 2000)]
    );
    assert_eq!(data.recent_play_seqs, vec![0, 2, 1, 3]);
    assert!(data.recorded_playback_in("b", "pb-1"), "the batch play keeps its playback id and web source");
    assert!(!data.recorded_playback_in("seed", "pb-1"), "the seed play carries no playback id");

    let mut capped = UserStateData::default();
    for index in 0..1500_i64 {
        capped.record_recent_play(&format!("track-{index}"), index + 1000);
    }
    capped.record_recent_plays(
        &[("new-1".to_string(), 3000), ("backdated".to_string(), 1), ("new-2".to_string(), 3001)],
        "",
        false,
    );
    assert_eq!(capped.recent_plays.len(), 1500);
    assert_eq!(capped.recent_plays.first(), Some(&("track-2".to_string(), 1002)));
    assert_eq!(capped.recent_plays[1498], ("new-1".to_string(), 3000));
    assert_eq!(capped.recent_plays.last(), Some(&("new-2".to_string(), 3001)));
    assert!(!capped.recent_plays.iter().any(|(id, _)| id == "backdated"));
}

#[test]
fn recent_plays_cap_keeps_the_newest_in_order() {
    let mut data = UserStateData::default();
    for index in 0..1505_i64 {
        data.record_recent_play(&format!("track-{index}"), index);
    }
    assert_eq!(data.recent_plays.len(), 1500);
    assert_eq!(data.recent_plays.first(), Some(&("track-5".to_string(), 5)));
    assert_eq!(data.recent_plays.last(), Some(&("track-1504".to_string(), 1504)));
}

#[tokio::test]
async fn state_file_without_recent_plays_loads_with_an_empty_list() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let path = user_file(dir.path(), "music:alice");
    let stored = UserStateData {
        username: "alice".to_string(),
        version: 3,
        starred: std::collections::HashMap::from([("song-9".to_string(), 900)]),
        ..UserStateData::default()
    };
    write_state_db(&path, &stored);
    let loaded = store.snapshot("music:alice").await.expect("stored state loads");
    assert_eq!(loaded.version, 3);
    assert_eq!(loaded.starred.get("song-9"), Some(&900));
    assert!(loaded.recent_plays.is_empty(), "no recent play records load empty: {:?}", loaded.recent_plays);
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn full_state_round_trips_through_flush_and_reload() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 111);
            data.set_starred("song-2".to_string(), 222);
            data.set_rating("album-1".to_string(), 4);
            data.set_rating("song-1".to_string(), 5);
            data.set_play("song-1".to_string(), super::PlayStat { count: 3, last_ms: 900 });
            data.upsert_playlist(super::PlaylistData {
                id: "pl-b".to_string(),
                name: "Second".to_string(),
                comment: Some("note".to_string()),
                public: true,
                created_ms: 10,
                changed_ms: 20,
                entries: vec!["song-2".to_string(), "song-1".to_string()],
                source_url: Some("https://example.test/pl".to_string()),
                order: 0,
                revision: 0,
            });
            data.upsert_playlist(super::PlaylistData {
                id: "pl-a".to_string(),
                name: "First".to_string(),
                comment: None,
                public: false,
                created_ms: 5,
                changed_ms: 6,
                entries: Vec::new(),
                source_url: None,
                order: 1,
                revision: 0,
            });
            let mut queue = data.play_queue.clone();
            queue.push_entry("song-1");
            queue.push_entry("song-2");
            queue.push_entry("song-9");
            queue.set_current_entry(2, 1234).expect("seed current entry");
            queue.changed_ms = 777;
            queue.changed_by = "webui".to_string();
            queue.revision = 7;
            data.replace_queue(queue);
            data.set_bookmark(
                "song-1".to_string(),
                super::BookmarkData {
                    position_ms: 42,
                    comment: "chorus".to_string(),
                    created_ms: 100,
                    changed_ms: 200,
                },
            );
            data.set_listenbrainz_token(Some("lb-token".to_string()));
            data.set_lastfm(Some(super::LastFmSessionData {
                session_key: "lf-key".to_string(),
                username: "lfalice".to_string(),
            }));
            data.lastfm_auth_attempt = 17;
            data.record_recent_play("song-2", 500);
            data.record_recent_play("song-1", 500);
            data.record_recent_play("song-9", 900);
            Ok(())
        })
        .await
        .expect("commit full state");
    store.flush_user("music:alice").await.expect("flush full state");

    let fresh = test_store(dir.path());
    let loaded = fresh.snapshot("music:alice").await.expect("reload full state");
    assert_eq!(loaded.username, "alice");
    assert_eq!(loaded.version, 1);
    assert_eq!(loaded.starred.len(), 2);
    assert_eq!(loaded.starred.get("song-1"), Some(&111));
    assert_eq!(loaded.starred.get("song-2"), Some(&222));
    assert_eq!(loaded.ratings.len(), 2);
    assert_eq!(loaded.ratings.get("album-1"), Some(&4));
    assert_eq!(loaded.ratings.get("song-1"), Some(&5));
    assert_eq!(loaded.plays.get("song-1"), Some(&super::PlayStat { count: 3, last_ms: 900 }));
    assert_eq!(loaded.playlists.len(), 2);
    assert_eq!(loaded.playlists[0].id, "pl-b", "playlist order survives the reload");
    assert_eq!(loaded.playlists[0].comment.as_deref(), Some("note"));
    assert_eq!(loaded.playlists[0].entries, ["song-2", "song-1"]);
    assert_eq!(loaded.playlists[0].source_url.as_deref(), Some("https://example.test/pl"));
    assert_eq!(loaded.playlists[1].id, "pl-a");
    assert_eq!(loaded.playlists[1].comment, None);
    assert_eq!(
        loaded
            .play_queue
            .entries
            .iter()
            .map(|entry| (entry.order, entry.entry_id, entry.track_id.as_str()))
            .collect::<Vec<_>>(),
        vec![
            (super::QUEUE_ORDER_STEP, 1, "song-1"),
            (2 * super::QUEUE_ORDER_STEP, 2, "song-2"),
            (3 * super::QUEUE_ORDER_STEP, 3, "song-9"),
        ]
    );
    assert_eq!(loaded.play_queue.current_entry_id, Some(2));
    assert_eq!(loaded.play_queue.position_ms, 1234);
    assert_eq!(loaded.play_queue.changed_ms, 777);
    assert_eq!(loaded.play_queue.changed_by, "webui");
    assert_eq!(loaded.play_queue.next_entry_id, 4);
    assert_eq!(loaded.play_queue.revision, 7);
    assert_eq!(loaded.bookmarks.get("song-1").map(|bookmark| bookmark.position_ms), Some(42));
    assert_eq!(loaded.bookmarks.get("song-1").map(|bookmark| bookmark.comment.as_str()), Some("chorus"));
    assert_eq!(loaded.listenbrainz_token.as_deref(), Some("lb-token"));
    assert_eq!(loaded.lastfm.as_ref().map(|lastfm| lastfm.username.as_str()), Some("lfalice"));
    assert_eq!(loaded.lastfm.as_ref().map(|lastfm| lastfm.session_key.as_str()), Some("lf-key"));
    assert_eq!(loaded.lastfm_auth_attempt, 17);
    assert_eq!(
        loaded.recent_plays,
        [("song-2".to_string(), 500), ("song-1".to_string(), 500), ("song-9".to_string(), 900)],
        "plays in one millisecond keep their order"
    );
}
