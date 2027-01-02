use super::*;

#[test]
fn queue_inserts_take_the_midpoint_and_the_front_takes_the_opening_gap() {
    let mut queue = QueueData::default();
    assert_eq!(queue.push_entry("a"), 1);
    assert_eq!(queue.push_entry("b"), 2);
    assert_eq!(queue.entries[0].order, QUEUE_ORDER_STEP);
    assert_eq!(queue.entries[1].order, 2 * QUEUE_ORDER_STEP);
    assert_eq!(queue.insert_at(1, &["x".to_string()]), vec![3]);
    assert_eq!(queue.entries[1].track_id, "x");
    assert_eq!(queue.entries[1].order, QUEUE_ORDER_STEP + QUEUE_ORDER_STEP / 2);
    assert_eq!(queue.insert_at(0, &["head".to_string()]), vec![4]);
    assert_eq!(queue.entries[0].track_id, "head");
    assert_eq!(queue.entries[0].order, QUEUE_ORDER_STEP / 2);
    assert_eq!(queue.next_entry_id, 5);
}

#[test]
fn queue_insert_without_a_gap_renumbers_the_whole_queue() {
    let mut queue = QueueData {
        entries: vec![
            QueueEntryData { order: 0, entry_id: 1, track_id: "a".to_string() },
            QueueEntryData { order: 1, entry_id: 2, track_id: "b".to_string() },
        ],
        next_entry_id: 3,
        ..Default::default()
    };
    assert_eq!(queue.insert_at(1, &["x".to_string()]), vec![3]);
    assert_eq!(
        queue.entries.iter().map(|entry| (entry.order, entry.entry_id, entry.track_id.as_str())).collect::<Vec<_>>(),
        vec![(QUEUE_ORDER_STEP, 1, "a"), (2 * QUEUE_ORDER_STEP, 3, "x"), (3 * QUEUE_ORDER_STEP, 2, "b"),]
    );
}

#[test]
fn queue_batch_insert_and_remove_keep_exact_order_and_fallback() {
    let mut queue = QueueData::default();
    for index in 0..50 {
        queue.push_entry(&format!("t{index}"));
    }
    let fresh: Vec<String> = (0..30).map(|index| format!("fresh-{index}")).collect();
    let created = queue.insert_at(10, &fresh);
    assert_eq!(created, (51..=80).collect::<Vec<u64>>());
    assert_eq!(queue.entries.len(), 80);
    let track_ids: Vec<&str> = queue.entries.iter().map(|entry| entry.track_id.as_str()).collect();
    assert_eq!(track_ids[9], "t9");
    assert_eq!(track_ids[10], "fresh-0");
    assert_eq!(track_ids[39], "fresh-29");
    assert_eq!(track_ids[40], "t10");
    assert!(queue.entries.windows(2).all(|pair| pair[0].order < pair[1].order), "orders stay increasing");
    queue.set_current_entry(created[5], 700).expect("current lands");
    let mut remove: Vec<u64> = created[..10].to_vec();
    remove.push(created[5]);
    queue.remove_entries(&remove).expect("batch remove lands");
    assert_eq!(queue.entries.len(), 70);
    assert_eq!(queue.current_entry_id, Some(created[10]), "the next survivor becomes current");
    assert_eq!(queue.position_ms, 0);
    let before: Vec<u64> = queue.entries.iter().map(|entry| entry.entry_id).collect();
    assert_eq!(queue.remove_entries(&[created[10], 999_999]), Err(UserStateError::Superseded));
    assert_eq!(
        queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<u64>>(),
        before,
        "a rejected batch remove stores nothing"
    );
}

#[test]
fn queue_remove_after_drops_the_tail_and_hands_current_to_the_anchor() {
    let mut queue = QueueData::default();
    for track in ["a", "b", "c", "d", "e"] {
        queue.push_entry(track);
    }
    queue.set_current_entry(4, 500).expect("current lands");
    assert_eq!(queue.remove_after(2), Ok(3));
    assert_eq!(queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(), vec![1, 2]);
    assert_eq!(queue.current_entry_id, Some(2), "the anchor becomes current when the tail held it");
    assert_eq!(queue.position_ms, 0);
    assert_eq!(queue.remove_after(2), Ok(0), "nothing after the anchor stays a no-op");
    assert_eq!(queue.remove_after(99), Err(UserStateError::Superseded));
    assert_eq!(
        queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(),
        vec![1, 2],
        "a rejected remove_after stores nothing"
    );
}

#[test]
fn queue_shuffle_after_rewrites_only_the_tail_orders_for_a_fixed_seed() {
    let mut queue = QueueData::default();
    for track in ["a", "b", "c", "d", "e"] {
        queue.push_entry(track);
    }
    queue.set_current_entry(2, 100).expect("current lands");
    queue.shuffle_after(Some(2), 42).expect("shuffle lands");
    assert_eq!(
        queue.entries.iter().map(|entry| entry.track_id.as_str()).collect::<Vec<_>>(),
        vec!["a", "b", "e", "c", "d"],
        "seed 42 turns the tail [c, d, e] into [e, c, d]"
    );
    assert_eq!(queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(), vec![1, 2, 5, 3, 4]);
    assert_eq!(queue.entries[0].order, QUEUE_ORDER_STEP, "the prefix keeps its orders");
    assert_eq!(queue.entries[1].order, 2 * QUEUE_ORDER_STEP);
    assert!(queue.entries.windows(2).all(|pair| pair[0].order < pair[1].order), "orders stay ascending");
    assert_eq!(queue.current_entry_id, Some(2));

    let mut whole = QueueData::default();
    for track in ["a", "b", "c", "d", "e"] {
        whole.push_entry(track);
    }
    whole.shuffle_after(None, 7).expect("whole shuffle lands");
    assert_eq!(
        whole.entries.iter().map(|entry| entry.track_id.as_str()).collect::<Vec<_>>(),
        vec!["c", "b", "a", "e", "d"],
        "seed 7 shuffles the whole queue into this exact order"
    );
    assert_eq!(whole.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(), vec![3, 2, 1, 5, 4]);
    let before = whole.entries.clone();
    assert_eq!(whole.shuffle_after(Some(99), 1), Err(UserStateError::Superseded));
    assert_eq!(whole.entries, before, "an unknown anchor changes nothing");
    assert_eq!(whole.shuffle_after(Some(4), 1), Ok(()), "entry 4 sits last, so nothing shuffles");
    assert_eq!(whole.entries, before);
}

#[test]
fn queue_move_and_remove_keep_entry_ids_and_fix_the_current_slot() {
    let mut queue = QueueData::default();
    queue.push_entry("a");
    queue.push_entry("b");
    queue.push_entry("c");
    queue.set_current_entry(2, 9000).expect("current lands");
    queue.move_entry(3, None).expect("move to front lands");
    assert_eq!(queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(), vec![3, 1, 2]);
    assert_eq!(queue.current_entry_id, Some(2));
    queue.remove_entries(&[2]).expect("remove lands");
    assert_eq!(queue.entries.iter().map(|entry| entry.entry_id).collect::<Vec<_>>(), vec![3, 1]);
    assert_eq!(queue.current_entry_id, Some(1), "the previous surviving entry takes the slot at the end");
    assert_eq!(queue.position_ms, 0);
    assert_eq!(queue.remove_entries(&[99]), Err(UserStateError::Superseded), "an unknown entry rejects whole");
    assert_eq!(queue.entries.len(), 2, "the rejected remove changed nothing");
}

#[test]
fn queue_append_flush_diff_writes_one_entry_record_plus_meta() {
    let mut persisted = UserStateData::default();
    persisted.play_queue.push_entry("a");
    persisted.play_queue.bump_revision();
    let mut current = persisted.clone();
    current.version += 1;
    assert_eq!(current.play_queue.push_entry("b"), 2);
    current.play_queue.bump_revision();
    let (upserts, deletes) = diff_records(&persisted, &current);
    assert!(deletes.is_empty(), "an append deletes nothing: {deletes:?}");
    assert_eq!(upserts.len(), 2, "one queue entry plus the meta record: {upserts:?}");
    assert_eq!(upserts.iter().filter(|(key, _)| key.0 == KIND_QUEUE_ENTRY).count(), 1);
    assert_eq!(upserts.iter().filter(|(key, _)| key.0 == KIND_META).count(), 1);
    assert_eq!(
        upserts.iter().find(|(key, _)| key.0 == KIND_QUEUE_ENTRY).map(|(key, _)| key.1.clone()),
        Some(format!("{:020}", 2 * QUEUE_ORDER_STEP))
    );
}

#[test]
fn queue_mutators_track_changed_orders_for_replace() {
    let mut queue = QueueData::default();
    queue.push_entry("song-1");
    queue.push_entry("song-2");
    let first_key = super::queue_entry_key(super::QUEUE_ORDER_STEP);
    let second_key = super::queue_entry_key(2 * super::QUEUE_ORDER_STEP);
    let mut data = UserStateData::default();
    data.replace_queue(queue);
    assert_eq!(data.dirty_records.len(), 2, "both inserted entries are pending: {:?}", data.dirty_records);
    assert!(data.dirty_records.contains(&first_key));
    assert!(data.dirty_records.contains(&second_key));
    assert!(data.removed_records.is_empty(), "nothing vanished: {:?}", data.removed_records);

    let mut next = data.play_queue.clone();
    next.remove_entries(&[1]).expect("entry one present");
    data.replace_queue(next);
    assert_eq!(data.dirty_records.len(), 1, "only the surviving entry stays pending");
    assert!(data.dirty_records.contains(&second_key));
    assert_eq!(data.removed_records.len(), 1, "the removed entry is pending deletion");
    assert!(data.removed_records.contains(&first_key));

    // A directly built queue carries no tracking, so the
    // replace falls back to the reference diff.
    let direct = QueueData {
        entries: vec![QueueEntryData {
            order: 9 * super::QUEUE_ORDER_STEP,
            entry_id: 7,
            track_id: "song-9".to_string(),
        }],
        next_entry_id: 8,
        ..QueueData::default()
    };
    data.replace_queue(direct);
    assert!(data.dirty_records.contains(&super::queue_entry_key(9 * super::QUEUE_ORDER_STEP)));
    assert!(data.removed_records.contains(&second_key), "the vanished entry is pending deletion");
    assert_eq!(data.play_queue.entries.len(), 1);
    assert_eq!(data.play_queue.entries[0].track_id, "song-9");
}

#[tokio::test]
async fn fresh_queue_replacement_deletes_vanished_entry_records() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            let mut queue = QueueData::default();
            queue.push_entry("song-1");
            queue.push_entry("song-2");
            data.replace_queue(queue);
            Ok(())
        })
        .await
        .expect("seed queue");
    store.flush_user("music:alice").await.expect("seed flush");
    // A fresh replacement built like the Subsonic save: the
    // counters carry over and every entry is minted anew, so
    // the tracked sets name only the new orders.
    store
        .update("music:alice", |data| {
            let mut queue = QueueData {
                next_entry_id: data.play_queue.next_entry_id,
                revision: data.play_queue.revision,
                position_version: data.play_queue.position_version,
                ..Default::default()
            };
            queue.push_entry("song-3");
            data.replace_queue(queue);
            Ok(())
        })
        .await
        .expect("replace queue");
    store.flush_user("music:alice").await.expect("replace flush");
    let on_disk = read_state_db(&user_file(dir.path(), "music:alice"));
    let tracks: Vec<&str> = on_disk.play_queue.entries.iter().map(|entry| entry.track_id.as_str()).collect();
    assert_eq!(tracks, vec!["song-3"], "the vanished entries stay deleted after a reload: {tracks:?}");
}
