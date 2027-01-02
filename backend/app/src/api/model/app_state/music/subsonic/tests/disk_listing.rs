use super::*;

#[tokio::test]
async fn disk_snapshots_cache_unchanged_files_and_skip_loaded_users() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let path = user_file(dir.path(), "music:bob");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
    let bob = UserStateData { username: "bob".to_string(), version: 1, ..UserStateData::default() };
    write_state_db(&path, &bob);

    let first = store.disk_snapshots().await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].username, "bob");
    assert_eq!(first[0].playlists.len(), 0);
    assert_eq!(store.disk_read_count(), 1);
    let second = store.disk_snapshots().await;
    assert_eq!(second.len(), 1);
    assert_eq!(store.disk_read_count(), 1);

    let mut changed = UserStateData { username: "bob".to_string(), version: 2, ..UserStateData::default() };
    changed.starred.insert("song-1".to_string(), 100);
    changed.playlists.push(super::PlaylistData {
        id: "pl-bob".to_string(),
        name: "Changed".to_string(),
        comment: None,
        public: true,
        created_ms: 1,
        changed_ms: 2,
        entries: vec!["song-1".to_string(), "song-2".to_string()],
        source_url: None,
        order: 0,
        revision: 1,
    });
    write_state_db(&path, &changed);
    bump_mtime(&path);
    let third = store.disk_snapshots().await;
    assert_eq!(store.disk_read_count(), 2);
    assert_eq!(third[0].playlists.len(), 1);
    assert_eq!(third[0].playlists[0].name, "Changed");
    assert_eq!(third[0].playlists[0].entry_count, 2);

    store.snapshot("music:bob").await.expect("bob loads in memory");
    let after_load = store.disk_snapshots().await;
    assert_eq!(after_load.len(), 0);
    assert_eq!(store.disk_read_count(), 2);
}

#[tokio::test(start_paused = true)]
async fn disk_listing_cache_reuses_the_scan_until_the_ttl_passes() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let path = user_file(dir.path(), "music:bob");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
    let playlist = |name: &str, order: u64| super::PlaylistData {
        id: format!("pl-{name}"),
        name: name.to_string(),
        comment: None,
        public: true,
        created_ms: 1,
        changed_ms: 1,
        entries: Vec::new(),
        source_url: None,
        order,
        revision: 1,
    };
    let mut bob = UserStateData { username: "bob".to_string(), version: 1, ..UserStateData::default() };
    bob.playlists.push(playlist("First", 0));
    write_state_db(&path, &bob);

    let first = store.disk_snapshots_cached().await;
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].playlists[0].name, "First");
    assert_eq!(store.disk_read_count(), 1);

    let mut changed = UserStateData { username: "bob".to_string(), version: 2, ..UserStateData::default() };
    changed.starred.insert("song-1".to_string(), 100);
    changed.playlists.push(playlist("Second", 0));
    write_state_db(&path, &changed);
    bump_mtime(&path);

    let second = store.disk_snapshots_cached().await;
    assert_eq!(second[0].playlists[0].name, "First");
    assert_eq!(store.disk_read_count(), 1);

    tokio::time::advance(std::time::Duration::from_secs(2)).await;
    let third = store.disk_snapshots_cached().await;
    assert_eq!(third[0].playlists[0].name, "Second");
    assert_eq!(store.disk_read_count(), 2);
}

#[tokio::test]
async fn find_playlist_owner_uses_loaded_state_without_a_disk_scan() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:alice", |data| {
            data.upsert_playlist(super::PlaylistData {
                id: "pl-1".to_string(),
                name: "Mix".to_string(),
                comment: None,
                public: true,
                created_ms: 1,
                changed_ms: 2,
                entries: vec!["song-1".to_string()],
                source_url: None,
                order: 0,
                revision: 0,
            });
            Ok(())
        })
        .await
        .expect("commit");
    let found = store.find_playlist_owner("pl-1").expect("owner found");
    assert_eq!(found.0, "alice");
    assert_eq!(found.1.name, "Mix");
    assert!(store.find_playlist_owner("pl-nope").is_none());
    assert_eq!(store.disk_read_count(), 0);
}

#[tokio::test]
async fn disk_playlist_never_serves_a_loaded_owner() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let path = user_file(dir.path(), "music:alice");
    let mut alice = UserStateData { username: "alice".to_string(), version: 1, ..UserStateData::default() };
    alice.upsert_playlist(super::PlaylistData {
        id: "pl-1".to_string(),
        name: "Mix".to_string(),
        comment: None,
        public: true,
        created_ms: 1,
        changed_ms: 1,
        entries: vec!["song-1".to_string()],
        source_url: None,
        order: 0,
        revision: 1,
    });
    write_state_db(&path, &alice);
    let (owner, playlist) = store.disk_playlist("pl-1").await.expect("the unloaded owner serves from disk");
    assert_eq!(owner, "alice");
    assert!(playlist.public);
    assert!(store.public_playlist_of("alice", "pl-1").await.is_some(), "unloaded owner");
    assert!(store.public_playlist_of("bob", "pl-1").await.is_none(), "another owner");
    store.snapshot("music:alice").await.expect("load");
    assert!(store.public_playlist_of("alice", "pl-1").await.is_some(), "the owner loaded meanwhile");
    store
        .update("music:alice", |data| {
            for playlist in &mut data.playlists {
                if playlist.id == "pl-1" {
                    playlist.public = false;
                }
            }
            data.touch_playlist("pl-1");
            Ok(())
        })
        .await
        .expect("turn private in memory");
    assert!(store.disk_playlist("pl-1").await.is_none(), "a loaded owner never serves its disk copy");
    assert!(store.public_playlist_of("alice", "pl-1").await.is_none(), "private in memory");
}

#[test]
fn disk_cache_inserts_are_fenced_by_the_cache_generation() {
    let snapshot = || super::CachedDiskSnapshot {
        modified: std::time::SystemTime::UNIX_EPOCH,
        len: 1,
        headers: std::sync::Arc::new(Vec::new()),
    };
    let mut cache = super::DiskHeaderCache::default();
    let path = std::path::PathBuf::from("bob.db");
    let generation = cache.generation();
    assert!(cache.insert_fenced(generation, path.clone(), snapshot()), "a current capture inserts");
    cache.remove(&path);
    assert!(!cache.insert_fenced(generation, path.clone(), snapshot()), "a remove fences earlier captures");
    assert!(
        cache.get(&path, std::time::SystemTime::UNIX_EPOCH, 1).is_none(),
        "the fenced insert leaves the cache without the path"
    );
    let generation = cache.generation();
    assert!(cache.insert_fenced(generation, path.clone(), snapshot()));
    cache.retain_seen(&std::collections::HashSet::new());
    assert!(!cache.insert_fenced(generation, path.clone(), snapshot()), "a shrink fences earlier captures");
    // Eviction past the bound bumps the generation as well.
    let mut cache = super::DiskHeaderCache::default();
    for index in 0..super::MAX_DISK_LISTING_FILES {
        let generation = cache.generation();
        assert!(cache.insert_fenced(generation, std::path::PathBuf::from(format!("u{index}.db")), snapshot()));
    }
    let generation = cache.generation();
    assert!(cache.insert_fenced(generation, std::path::PathBuf::from("overflow.db"), snapshot()));
    assert_ne!(cache.generation(), generation, "the eviction bumps the generation");
    assert!(
        !cache.insert_fenced(generation, std::path::PathBuf::from("late.db"), snapshot()),
        "the eviction fences earlier captures"
    );
}

#[tokio::test]
async fn disk_listing_cache_invalidates_when_a_key_is_added() {
    let dir = TempDir::new().expect("temp dir");
    let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
    store.seed_accounts_for_test(&[("alice", Some("alice"))]);
    for (key, username) in [("music:alice", "alice"), ("music:bob", "bob")] {
        let path = user_file(dir.path(), key);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let data = UserStateData { username: username.to_string(), version: 1, ..UserStateData::default() };
        write_state_db(&path, &data);
    }
    let first = store.disk_snapshots_cached().await;
    let first_names: Vec<&str> = first.iter().map(|listing| listing.username.as_str()).collect();
    assert_eq!(first_names, vec!["alice"], "bob is not configured yet");

    // Bob joins without any removal or rename. The cached
    // listing must not hide his existing file until the TTL.
    store.seed_accounts_for_test(&[("alice", Some("alice")), ("bob", Some("bob"))]);
    let second = store.disk_snapshots_cached().await;
    let second_names: Vec<&str> = second.iter().map(|listing| listing.username.as_str()).collect();
    assert_eq!(second_names, vec!["alice", "bob"], "adding a key invalidates the cached listing");
}

#[tokio::test]
async fn disk_listing_shows_only_configured_accounts() {
    let dir = TempDir::new().expect("temp dir");
    let write_file = |key: &str, username: &str| {
        let path = user_file(dir.path(), key);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let data = UserStateData {
            username: username.to_string(),
            version: 1,
            playlists: vec![super::PlaylistData {
                id: format!("pl-{username}"),
                name: "Mix".to_string(),
                comment: None,
                public: true,
                created_ms: 1,
                changed_ms: 2,
                entries: Vec::new(),
                source_url: None,
                order: 0,
                revision: 0,
            }],
            ..UserStateData::default()
        };
        write_state_db(&path, &data);
        path
    };
    write_file("music:alice", "alice");
    let ghost_path = write_file("ghost", "ghost");
    let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
    store.seed_accounts_for_test(&[("alice", Some("alice"))]);
    let listing = store.disk_snapshots().await;
    assert_eq!(listing.len(), 1, "only the configured account lists");
    assert_eq!(listing[0].username, "alice");
    assert_eq!(listing[0].playlists[0].id, "pl-alice");
    assert!(ghost_path.exists(), "listing alone deletes nothing");
}

#[tokio::test]
async fn listing_after_unload_includes_the_unloaded_user() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    store
        .update("music:bob", |data| {
            let order = data.next_playlist_order;
            data.next_playlist_order = data.next_playlist_order.saturating_add(1);
            data.upsert_playlist(super::PlaylistData {
                id: "pl-bob".to_string(),
                name: "BobPublic".to_string(),
                comment: None,
                public: true,
                created_ms: 1,
                changed_ms: 1,
                entries: vec!["song-1".to_string()],
                source_url: None,
                order,
                revision: 1,
            });
            Ok(())
        })
        .await
        .expect("commit");
    store.flush_user("music:bob").await.expect("flush");
    // Prime the listing cache while bob is loaded: a loaded
    // owner stays out of the disk listing.
    let primed = store.disk_snapshots_cached().await;
    assert!(primed.iter().all(|listing| listing.username != "bob"), "loaded bob stays out: {primed:?}");
    let entry = store.entry_for("music:bob");
    backdate_access(&entry, 301);
    store.unload_idle_entries().await;
    assert!(!store.is_loaded("music:bob"), "bob unloads");
    let listing = store.disk_snapshots_cached().await;
    let bob = listing.iter().find(|listing| listing.username == "bob").expect("bob lists after unload");
    assert_eq!(bob.playlists.len(), 1);
    assert_eq!(bob.playlists[0].id, "pl-bob");
    assert!(bob.playlists[0].public);
}

#[tokio::test]
async fn header_listing_of_unloaded_user_reads_no_entry_records() {
    let dir = TempDir::new().expect("temp dir");
    let store = test_store(dir.path());
    let path = user_file(dir.path(), "music:bob");
    std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
    let bob = UserStateData {
        username: "bob".to_string(),
        version: 1,
        playlists: vec![super::PlaylistData {
            id: "pl-bob".to_string(),
            name: "BobList".to_string(),
            comment: None,
            public: true,
            created_ms: 1,
            changed_ms: 1,
            entries: vec!["song-1".to_string(), "song-2".to_string()],
            source_url: None,
            order: 0,
            revision: 1,
        }],
        ..UserStateData::default()
    };
    write_state_db(&path, &bob);
    // Remove every entry record: the listing must still answer
    // the header with its stored count, which only the header
    // record carries.
    {
        let mut tree =
            tuliprox_repository::BPlusTreeUpdate::<super::StateKey, super::StateRecord>::try_new_with_backoff(&path)
                .expect("open state db");
        let deletes = [super::playlist_entry_key("pl-bob", 0), super::playlist_entry_key("pl-bob", 1)];
        let refs: Vec<&super::StateKey> = deletes.iter().collect();
        tree.delete_batch(&refs).expect("delete entry records");
        tree.commit().expect("commit deletes");
    }
    bump_mtime(&path);
    let listing = store.disk_snapshots().await;
    assert_eq!(listing.len(), 1);
    assert_eq!(listing[0].username, "bob");
    assert_eq!(listing[0].playlists.len(), 1);
    assert_eq!(listing[0].playlists[0].id, "pl-bob");
    assert_eq!(listing[0].playlists[0].entry_count, 2, "the count comes from the header record alone");
    assert!(!store.is_loaded("music:bob"), "the listing loads no state");
}

#[tokio::test]
async fn disk_listing_lru_drops_the_oldest_file_at_257() {
    let dir = TempDir::new().expect("temp dir");
    let names: Vec<String> = (0..257).map(|index| format!("user-{index}")).collect();
    let accounts: Vec<(&str, Option<&str>)> = names.iter().map(|name| (name.as_str(), Some(name.as_str()))).collect();
    let store = SubsonicUserState::open(dir.path().to_path_buf(), None);
    store.seed_accounts_for_test(&accounts);
    for name in &names {
        let path = user_file_for_key(dir.path(), &format!("music:{name}"));
        std::fs::create_dir_all(path.parent().expect("parent")).expect("users dir");
        let data = UserStateData { username: name.clone(), version: 1, ..UserStateData::default() };
        write_state_db(&path, &data);
    }
    let first = store.disk_snapshots().await;
    assert_eq!(first.len(), 257);
    assert_eq!(store.disk_read_count(), 257);
    assert_eq!(super::lock(&store.disk_cache).by_path.len(), 256, "the listing cache holds at most 256 files");
    let second = store.disk_snapshots().await;
    assert_eq!(second.len(), 257);
    assert_eq!(store.disk_read_count(), 258, "only the evicted file reads again");
}
