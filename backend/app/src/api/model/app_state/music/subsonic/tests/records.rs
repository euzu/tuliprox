use super::*;

#[tokio::test]
async fn playlist_edit_writes_only_the_touched_entry_records_and_header() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            let order = data.next_playlist_order;
            data.next_playlist_order = data.next_playlist_order.saturating_add(1);
            data.upsert_playlist(super::PlaylistData {
                id: "pl-1".to_string(),
                name: "Mix".to_string(),
                comment: None,
                public: false,
                created_ms: 1,
                changed_ms: 1,
                entries: vec!["a".to_string(), "b".to_string(), "c".to_string(), "d".to_string()],
                source_url: None,
                order,
                revision: 1,
            });
            Ok(())
        })
        .await
        .expect("seed commit");
    store.flush_user("music:alice").await.expect("seed flush");
    let entry = store.entry_for("music:alice");
    store
        .update("music:alice", |data| {
            let playlist = data.playlists.iter_mut().find(|playlist| playlist.id == "pl-1").expect("playlist");
            playlist.entries[1] = "x".to_string();
            playlist.changed_ms = 2;
            playlist.bump_revision();
            data.touch_playlist("pl-1");
            Ok(())
        })
        .await
        .expect("edit commit");
    let snapshot = entry.capture("alice");
    assert_eq!(count_kind(&snapshot.upserts, super::KIND_PLAYLIST), 1, "the header is rewritten");
    assert_eq!(count_kind(&snapshot.upserts, super::KIND_PLAYLIST_ENTRY), 1, "only the touched entry writes");
    assert_eq!(count_kind(&snapshot.upserts, super::KIND_META), 1);
    assert_eq!(snapshot.upserts.len(), 3);
    assert_eq!(snapshot.deletes.len(), 0);
    let header = snapshot
        .upserts
        .iter()
        .find(|(key, _)| key.0 == super::KIND_PLAYLIST)
        .map(|(_, record)| record)
        .expect("header upsert");
    match header {
        super::StateRecord::Playlist(stored) => assert_eq!(stored.entry_count, 4),
        other => panic!("expected a header record, got {other:?}"),
    }
    match persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", snapshot)
        .await
        .expect("persist")
    {
        PersistOutcome::Written { upserts, deletes } => {
            assert_eq!(upserts, 3);
            assert_eq!(deletes, 0);
        }
        outcome => panic!("expected a written flush, got {outcome:?}"),
    }
    store
        .update("music:alice", |data| {
            let playlist = data.playlists.iter_mut().find(|playlist| playlist.id == "pl-1").expect("playlist");
            playlist.entries.pop();
            playlist.bump_revision();
            data.touch_playlist("pl-1");
            Ok(())
        })
        .await
        .expect("tail edit commit");
    let snapshot = entry.capture("alice");
    assert_eq!(count_kind(&snapshot.upserts, super::KIND_PLAYLIST_ENTRY), 0, "no entry writes on a tail pop");
    assert_eq!(count_delete_kind(&snapshot.deletes, super::KIND_PLAYLIST_ENTRY), 1, "the tail entry deletes");
    assert_eq!(snapshot.deletes.len(), 1);
    match persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", snapshot)
        .await
        .expect("persist")
    {
        PersistOutcome::Written { upserts, deletes } => {
            assert_eq!(upserts, 2, "header and meta");
            assert_eq!(deletes, 1);
        }
        outcome => panic!("expected a written flush, got {outcome:?}"),
    }
    let fresh = test_store(dir.path());
    let loaded = fresh.snapshot("music:alice").await.expect("reload");
    assert_eq!(loaded.playlists.len(), 1);
    assert_eq!(loaded.playlists[0].entries, ["a".to_string(), "x".to_string(), "c".to_string()]);
}

#[tokio::test]
async fn single_star_change_after_flush_writes_star_and_meta() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            Ok(())
        })
        .await
        .expect("first commit");
    store.flush_user("music:alice").await.expect("first flush");
    let entry = store.entry_for("music:alice");

    store
        .update("music:alice", |data| {
            data.set_starred("song-2".to_string(), 200);
            Ok(())
        })
        .await
        .expect("star commit");
    let snapshot = entry.capture("alice");
    assert_eq!(count_kind(&snapshot.upserts, super::KIND_STAR), 1, "only the new star record is written");
    assert_eq!(count_kind(&snapshot.upserts, super::KIND_META), 1, "the meta record carries the new version");
    assert_eq!(snapshot.deletes.len(), 0, "nothing is deleted");
    match persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", snapshot)
        .await
        .expect("persist")
    {
        PersistOutcome::Written { upserts, deletes } => {
            assert_eq!(upserts, 2, "the star and meta records are written");
            assert_eq!(deletes, 0);
        }
        outcome => panic!("expected a written flush, got {outcome:?}"),
    }
    let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
    assert_eq!(on_disk.version, 2, "the flushed version reaches disk");
    assert_eq!(on_disk.starred.get("song-1"), Some(&100));
    assert_eq!(on_disk.starred.get("song-2"), Some(&200));
}

#[tokio::test]
async fn playlist_removal_and_unstar_delete_one_record_each() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            data.set_starred("song-2".to_string(), 200);
            for id in ["pl-1", "pl-2"] {
                let order = data.next_playlist_order;
                data.next_playlist_order = data.next_playlist_order.saturating_add(1);
                data.upsert_playlist(super::PlaylistData {
                    id: id.to_string(),
                    name: id.to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1,
                    changed_ms: 1,
                    entries: Vec::new(),
                    source_url: None,
                    order,
                    revision: 0,
                });
            }
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");

    store
        .update("music:alice", |data| {
            data.remove_playlist("pl-2");
            Ok(())
        })
        .await
        .expect("playlist removal commit");
    match persist_current(&store, "music:alice", "alice").await {
        PersistOutcome::Written { upserts, deletes } => {
            assert_eq!(deletes, 1, "only the removed playlist record is deleted");
            assert_eq!(upserts, 1, "only the meta record is written");
        }
        outcome => panic!("expected a written flush, got {outcome:?}"),
    }

    store
        .update("music:alice", |data| {
            data.remove_starred("song-1");
            Ok(())
        })
        .await
        .expect("unstar commit");
    match persist_current(&store, "music:alice", "alice").await {
        PersistOutcome::Written { upserts, deletes } => {
            assert_eq!(deletes, 1, "only the unstarred record is deleted");
            assert_eq!(upserts, 1, "only the meta record is written");
        }
        outcome => panic!("expected a written flush, got {outcome:?}"),
    }
    let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
    assert_eq!(on_disk.playlists.len(), 1);
    assert_eq!(on_disk.playlists[0].id, "pl-1");
    assert!(!on_disk.starred.contains_key("song-1"));
    assert_eq!(on_disk.starred.get("song-2"), Some(&200));
}

#[tokio::test]
async fn playlist_removal_of_first_of_three_deletes_one_record() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            for id in ["pl-1", "pl-2", "pl-3"] {
                let order = data.next_playlist_order;
                data.next_playlist_order = data.next_playlist_order.saturating_add(1);
                data.upsert_playlist(super::PlaylistData {
                    id: id.to_string(),
                    name: id.to_string(),
                    comment: None,
                    public: false,
                    created_ms: 1,
                    changed_ms: 1,
                    entries: vec!["song-1".to_string(), "song-2".to_string()],
                    source_url: None,
                    order,
                    revision: 0,
                });
            }
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");
    let entry = store.entry_for("music:alice");

    store
        .update("music:alice", |data| {
            data.remove_playlist("pl-1");
            Ok(())
        })
        .await
        .expect("removal commit");
    let snapshot = entry.capture("alice");
    assert_eq!(count_kind(&snapshot.upserts, super::KIND_PLAYLIST), 0, "surviving playlists keep their records");
    assert_eq!(
        count_delete_kind(&snapshot.deletes, super::KIND_PLAYLIST),
        1,
        "only the removed playlist record is deleted"
    );
    match persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", snapshot)
        .await
        .expect("persist")
    {
        PersistOutcome::Written { upserts, deletes } => {
            assert_eq!(upserts, 1, "only the meta record is written");
            assert_eq!(deletes, 3, "the header plus its two entry records are deleted");
        }
        outcome => panic!("expected a written flush, got {outcome:?}"),
    }
    let fresh = test_store(dir.path());
    let loaded = fresh.snapshot("music:alice").await.expect("reload");
    let ids: Vec<&str> = loaded.playlists.iter().map(|playlist| playlist.id.as_str()).collect();
    assert_eq!(ids, ["pl-2", "pl-3"]);
    assert_eq!(loaded.playlists[0].entries, ["song-1", "song-2"]);
}

#[tokio::test]
async fn recent_play_at_cap_writes_one_upsert_and_one_delete() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            for index in 0..1500_i64 {
                data.record_recent_play(&format!("track-{index}"), index + 1000);
            }
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:alice").await.expect("flush");
    let entry = store.entry_for("music:alice");

    store
        .update("music:alice", |data| {
            data.record_recent_play("track-new", 3000);
            Ok(())
        })
        .await
        .expect("play commit");
    let snapshot = entry.capture("alice");
    assert_eq!(count_kind(&snapshot.upserts, super::KIND_RECENT_PLAY), 1, "only the new play record is written");
    assert_eq!(
        count_delete_kind(&snapshot.deletes, super::KIND_RECENT_PLAY),
        1,
        "only the oldest play record is deleted"
    );
    match persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", snapshot)
        .await
        .expect("persist")
    {
        PersistOutcome::Written { upserts, deletes } => {
            assert_eq!(upserts, 2, "the meta record and the new play record are written");
            assert_eq!(deletes, 1);
        }
        outcome => panic!("expected a written flush, got {outcome:?}"),
    }
    let fresh = test_store(dir.path());
    let loaded = fresh.snapshot("music:alice").await.expect("reload");
    assert_eq!(loaded.recent_plays.len(), 1500);
    assert_eq!(loaded.recent_plays.first(), Some(&("track-1".to_string(), 1001)));
    assert_eq!(loaded.recent_plays.last(), Some(&("track-new".to_string(), 3000)));
}

#[tokio::test]
async fn position_save_writes_only_the_meta_record_without_state_records() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.set_starred("song-1".to_string(), 100);
            let mut queue = data.play_queue.clone();
            queue.push_entry("song-1");
            queue.push_entry("song-2");
            queue.set_current_entry(1, 0).expect("seed current entry");
            data.replace_queue(queue);
            Ok(())
        })
        .await
        .expect("seed commit");
    store.flush_user("music:alice").await.expect("seed flush");
    super::reset_state_records_calls_for_test();

    store
        .update("music:alice", |data| data.set_queue_position(1, 42_000, 5_000, "webui"))
        .await
        .expect("position commit");
    let entry = store.entry_for("music:alice");
    let snapshot = entry.capture("alice");
    assert_eq!(snapshot.upserts.len(), 1, "only the meta record is written: {:?}", snapshot.upserts);
    assert_eq!(snapshot.upserts[0].0, (super::KIND_META, String::new()));
    assert_eq!(snapshot.deletes.len(), 0, "nothing is deleted");
    match persist_snapshot(&store.storage_dir, &store.pending_dir_syncs, &entry, "music:alice", "alice", snapshot)
        .await
        .expect("persist")
    {
        PersistOutcome::Written { upserts, deletes } => {
            assert_eq!(upserts, 1);
            assert_eq!(deletes, 0);
        }
        outcome => panic!("expected a written flush, got {outcome:?}"),
    }
    assert_eq!(super::state_records_calls_for_test(), 0, "the normal flush path builds no whole-state records");
    let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
    assert_eq!(on_disk.version, 2);
    assert_eq!(on_disk.play_queue.position_ms, 42_000);
    assert_eq!(on_disk.play_queue.current_entry_id, Some(1));
    assert_eq!(on_disk.play_queue.entries.len(), 2, "queue entries stay stored");
    assert_eq!(on_disk.starred.get("song-1"), Some(&100), "seeded star stays stored");
}
