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
