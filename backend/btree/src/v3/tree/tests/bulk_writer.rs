use super::{BPlusTree, BPlusTreeBulkWriter, BPlusTreeQuery, BPlusTreeUpdate};
use crate::BPlusTreeMetadata;
use std::{fs, io};

#[test]
fn unordered_entries_are_stored_in_key_order_and_the_last_value_wins() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("bulk.db");
    let mut writer = BPlusTreeBulkWriter::<u32, String>::try_new(&path)?;
    for key in (0..500u32).rev() {
        writer.push(key, &format!("old-{key}"))?;
    }
    for key in (0..500u32).step_by(7) {
        writer.push(key, &format!("mid-{key}"))?;
        // Larger than a page, so the value lands in an overflow chain.
        writer.push(key, &format!("new-{key}-").repeat(900))?;
    }

    assert_eq!(writer.finish(BPlusTreeMetadata::TargetIdMapping(9))?, 500);

    let mut query = BPlusTreeQuery::<u32, String>::try_new(&path)?;
    assert_eq!(query.metadata(), &BPlusTreeMetadata::TargetIdMapping(9));
    let entries = query.iter().collect::<io::Result<Vec<_>>>()?;
    let expected = (0..500u32)
        .map(|key| (key, if key % 7 == 0 { format!("new-{key}-").repeat(900) } else { format!("old-{key}") }))
        .collect::<Vec<_>>();
    assert_eq!(entries, expected);
    Ok(())
}

#[test]
fn a_bulk_written_database_accepts_updates() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("bulk-update.db");
    let mut writer = BPlusTreeBulkWriter::<u32, String>::try_new(&path)?;
    writer.push(2, &"two".to_string())?;
    writer.push(1, &"one".to_string())?;
    assert_eq!(writer.finish(BPlusTreeMetadata::Empty)?, 2);

    let mut updater = BPlusTreeUpdate::<u32, String>::try_new(&path)?;
    updater.upsert(&3, &"three".to_string())?;
    updater.commit()?;
    drop(updater);

    let mut query = BPlusTreeQuery::<u32, String>::try_new(&path)?;
    assert_eq!(query.iter().map(|entry| entry.map(|(key, _)| key)).collect::<io::Result<Vec<_>>>()?, vec![1, 2, 3]);
    Ok(())
}

#[test]
fn an_empty_writer_replaces_the_database_with_an_empty_one() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("bulk-empty.db");
    let mut tree = BPlusTree::new();
    tree.insert(1u32, "one".to_string());
    tree.store(&path)?;

    assert_eq!(BPlusTreeBulkWriter::<u32, String>::try_new(&path)?.finish(BPlusTreeMetadata::Empty)?, 0);

    assert_eq!(BPlusTreeQuery::<u32, String>::try_new(&path)?.iter().count(), 0);
    Ok(())
}

#[test]
fn a_dropped_writer_leaves_the_database_and_directory_untouched() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("bulk-dropped.db");
    let mut tree = BPlusTree::new();
    tree.insert(1u32, "one".to_string());
    tree.store(&path)?;
    let database = fs::read(&path)?;
    let files = fs::read_dir(dir.path())?.count();

    let mut writer = BPlusTreeBulkWriter::<u32, String>::try_new(&path)?;
    writer.push(2, &"two".to_string())?;
    drop(writer);

    assert_eq!(fs::read(&path)?, database);
    assert_eq!(fs::read_dir(dir.path())?.count(), files);
    Ok(())
}

#[test]
fn indexed_finish_matches_sorted_store_with_duplicates() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let bulk_path = dir.path().join("bulk-indexed.db");
    let bulk_index = crate::common::get_file_path_for_db_index(&bulk_path);
    let reference_path = dir.path().join("reference-indexed.db");
    let reference_index = crate::common::get_file_path_for_db_index(&reference_path);

    // Fixed expected entries: the last value pushed for a key wins.
    let expected: Vec<(u32, String)> =
        (0..120u32).map(|key| (key, format!("value-{key}-{}", "x".repeat((key % 5) as usize)))).collect();

    let mut writer = BPlusTreeBulkWriter::<u32, String>::try_new(&bulk_path)?;
    for (key, value) in expected.iter().rev() {
        writer.push(*key, value)?;
    }
    for key in (0..120u32).step_by(11) {
        writer.push(key, &format!("stale-{key}"))?;
        let winner = &expected[key as usize].1;
        writer.push(key, winner)?;
    }
    let (committed, bulk_root) = writer.finish_with_index(BPlusTreeMetadata::Empty, String::len);
    assert!(committed);
    let bulk_root = bulk_root?;

    let (reference_committed, reference_root) = BPlusTree::<u32, String>::store_sorted_with_index_published(
        &reference_path,
        BPlusTreeMetadata::Empty,
        expected.clone(),
        String::len,
    );
    assert!(reference_committed);
    assert_eq!(bulk_root, reference_root?);

    let bulk_entries = BPlusTreeQuery::<u32, String>::try_new(&bulk_path)?.iter().collect::<io::Result<Vec<_>>>()?;
    assert_eq!(bulk_entries, expected);

    let bulk_query = BPlusTreeQuery::<u32, String>::try_new(&bulk_path)?;
    let (bulk_id, bulk_gen) = bulk_query.snapshot_identity();
    let reference_query = BPlusTreeQuery::<u32, String>::try_new(&reference_path)?;
    let (reference_id, reference_gen) = reference_query.snapshot_identity();
    let read_index = |index: &std::path::Path, id: [u8; 16], generation: u64| -> io::Result<Vec<(usize, u32)>> {
        let mut reader = crate::sorted_index::v4::Reader::<usize, u32>::open(index, id, generation)?;
        let mut entries = Vec::new();
        while let Some(entry) = reader.read_next()? {
            entries.push((entry.sort_key, entry.primary_key));
        }
        Ok(entries)
    };
    assert_eq!(read_index(&bulk_index, bulk_id, bulk_gen)?, read_index(&reference_index, reference_id, reference_gen)?);
    assert_eq!(fs::read(&bulk_index)?.get(64..), fs::read(&reference_index)?.get(64..));
    Ok(())
}

#[test]
fn indexed_empty_finish_matches_empty_sorted_store() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    let bulk_path = dir.path().join("bulk-empty-indexed.db");
    let bulk_index = crate::common::get_file_path_for_db_index(&bulk_path);
    let reference_path = dir.path().join("reference-empty-indexed.db");
    let reference_index = crate::common::get_file_path_for_db_index(&reference_path);

    let (committed, root) = BPlusTreeBulkWriter::<u32, String>::try_new(&bulk_path)?
        .finish_with_index(BPlusTreeMetadata::Empty, String::len);
    assert!(committed);
    let root = root?;
    let reference_root = BPlusTree::<u32, String>::store_sorted_with_index(
        &reference_path,
        BPlusTreeMetadata::Empty,
        std::iter::empty(),
        String::len,
    )?;
    assert_eq!(root, reference_root);
    assert_eq!(BPlusTreeQuery::<u32, String>::try_new(&bulk_path)?.iter().count(), 0);
    assert_eq!(fs::read(&bulk_index)?.get(64..), fs::read(&reference_index)?.get(64..));
    Ok(())
}

#[test]
fn failed_indexed_finish_publishes_no_index() -> io::Result<()> {
    let dir = tempfile::tempdir()?;
    // The destination is a directory, so the database rename cannot land.
    let path = dir.path().join("blocked.db");
    fs::create_dir(&path)?;
    let index = crate::common::get_file_path_for_db_index(&path);

    let mut writer = BPlusTreeBulkWriter::<u32, String>::try_new(&path)?;
    writer.push(1, &"one".to_string())?;
    let (committed, result) = writer.finish_with_index(BPlusTreeMetadata::Empty, String::len);

    assert!(!committed);
    assert!(result.is_err());
    assert!(path.is_dir());
    assert!(!index.try_exists()?);
    Ok(())
}
