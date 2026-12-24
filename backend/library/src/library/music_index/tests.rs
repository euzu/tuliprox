use super::{
    index_letter, track_id, AlbumListQuery, AlbumListType, MusicArtist, MusicIndex, MusicIndexHolder, MusicScanDir,
    SearchQuery,
};
use crate::library::{MediaMetadata, MetadataCacheEntry, MusicMetadata};
use shared::model::LibraryContentType;
use std::sync::Arc;

const ARTICLES: &str = "The El La Los Las Le Les Die Der Das";

fn entry(path: &str, metadata: MusicMetadata) -> MetadataCacheEntry {
    MetadataCacheEntry::new(path.to_string(), 1, 1, MediaMetadata::Music(metadata))
}

fn track(path: &str, title: &str, artist: &str, album: &str) -> MetadataCacheEntry {
    entry(
        path,
        MusicMetadata {
            title: title.to_string(),
            artist: artist.to_string(),
            album: album.to_string(),
            album_artist: Some(artist.to_string()),
            ..MusicMetadata::default()
        },
    )
}

fn scan_dir(path: &str) -> MusicScanDir {
    MusicScanDir {
        path: path.to_string(),
        name: String::new(),
        content_type: LibraryContentType::Music,
        recursive: true,
        name_pattern: String::new(),
    }
}

fn build(entries: &[MetadataCacheEntry], dirs: &[MusicScanDir]) -> MusicIndex {
    MusicIndex::build(entries, dirs, ARTICLES)
}

fn artist_named<'a>(index: &'a MusicIndex, name: &str) -> &'a MusicArtist {
    index.artists().iter().find(|artist| artist.name.as_ref() == name).expect("artist fixture")
}

fn sorted_ids(ids: &[Arc<str>]) -> Vec<String> {
    let mut values: Vec<String> = ids.iter().map(std::string::ToString::to_string).collect();
    values.sort();
    values
}

#[test]
fn ids_have_kind_prefix_and_stay_stable_when_shuffled() {
    let entries = vec![
        track("/lib/Beatles/Abbey/01.mp3", "One", "The Beatles", "Abbey"),
        track("/lib/Beatles/Abbey/02.mp3", "Two", "The Beatles", "Abbey"),
        track("/lib/Who/Quad/01.mp3", "Three", "The Who", "Quad"),
    ];
    let dirs = vec![scan_dir("/lib")];
    let first = build(&entries, &dirs);
    let track_entry = first.tracks().first().expect("track");
    assert!(track_entry.id.starts_with("tr-"));
    assert_eq!(track_entry.id.len(), 19);
    assert!(track_entry.id[3..].chars().all(|c| c.is_ascii_hexdigit()));
    let album_entry = first.albums().first().expect("album");
    assert!(album_entry.id.starts_with("al-"));
    assert_eq!(album_entry.id.len(), 19);
    let artist_entry = first.artists().first().expect("artist");
    assert!(artist_entry.id.starts_with("ar-"));
    assert_eq!(artist_entry.id.len(), 19);

    let mut shuffled = entries.clone();
    shuffled.reverse();
    let second = build(&shuffled, &dirs);
    assert_eq!(
        sorted_ids(&first.tracks().iter().map(|track| Arc::clone(&track.id)).collect::<Vec<Arc<str>>>()),
        sorted_ids(&second.tracks().iter().map(|track| Arc::clone(&track.id)).collect::<Vec<Arc<str>>>())
    );
    assert_eq!(
        sorted_ids(&first.albums().iter().map(|album| Arc::clone(&album.id)).collect::<Vec<Arc<str>>>()),
        sorted_ids(&second.albums().iter().map(|album| Arc::clone(&album.id)).collect::<Vec<Arc<str>>>())
    );
    assert_eq!(
        sorted_ids(&first.artists().iter().map(|artist| Arc::clone(&artist.id)).collect::<Vec<Arc<str>>>()),
        sorted_ids(&second.artists().iter().map(|artist| Arc::clone(&artist.id)).collect::<Vec<Arc<str>>>())
    );
    assert_eq!(
        sorted_ids(&first.dirs().iter().map(|dir| Arc::clone(&dir.id)).collect::<Vec<Arc<str>>>()),
        sorted_ids(&second.dirs().iter().map(|dir| Arc::clone(&dir.id)).collect::<Vec<Arc<str>>>())
    );
}

#[test]
fn public_track_id_matches_the_index_track_id_for_the_same_path() {
    let path = "/lib/Beatles/Abbey/01.mp3";
    let index = build(&[track(path, "One", "The Beatles", "Abbey")], &[scan_dir("/lib")]);
    let expected = track_id(path);
    assert_eq!(index.tracks().len(), 1);
    assert_eq!(index.tracks()[0].id, expected);
    assert_eq!(index.track(expected.as_ref()).map(|track| track.path.as_ref()), Some(path));
}

#[test]
fn compilation_album_groups_under_album_artist() {
    let mut entries = Vec::new();
    for (number, artist) in ["Artist A", "Artist B", "Artist C"].iter().enumerate() {
        entries.push(entry(
            &format!("/lib/Various/Hits/{number:02}.mp3"),
            MusicMetadata {
                title: format!("Song {number}"),
                artist: (*artist).to_string(),
                album_artist: Some("Various Artists".to_string()),
                album: "Hits".to_string(),
                compilation: true,
                ..MusicMetadata::default()
            },
        ));
    }
    let index = build(&entries, &[scan_dir("/lib")]);
    assert_eq!(index.albums().len(), 1);
    let album = &index.albums()[0];
    assert!(album.compilation);
    assert_eq!(album.song_count, 3);
    assert_eq!(index.artists()[album.album_artist_id].name.as_ref(), "Various Artists");
    for name in ["Artist A", "Artist B", "Artist C"] {
        let artist = artist_named(&index, name);
        assert!(!artist.is_album_artist);
        assert_eq!(artist.album_count, 0);
    }
    let top = index.top_level_artists(None);
    let top_names: Vec<&str> = top
        .iter()
        .flat_map(|group| group.artist_ids.iter())
        .map(|artist_id| index.artists()[*artist_id].name.as_ref())
        .collect();
    assert_eq!(top_names, vec!["Various Artists"]);
    let resolved: Vec<usize> = index.tracks()[0].artist_ids.clone();
    assert_eq!(resolved.len(), 1);
    assert_eq!(index.tracks_of_album(&album.id).len(), 3);
}

#[test]
fn same_album_name_by_different_artists_stays_two_albums() {
    let entries = vec![
        track("/lib/X/01.mp3", "One", "Artist X", "Greatest"),
        track("/lib/Y/01.mp3", "Two", "Artist Y", "Greatest"),
    ];
    let index = build(&entries, &[scan_dir("/lib")]);
    assert_eq!(index.albums().len(), 2);
    assert_ne!(index.albums()[0].id, index.albums()[1].id);
}

#[test]
fn musicbrainz_album_id_spans_two_folders_as_one_album() {
    let mut one = track("/one/A/01.mp3", "One", "Artist", "Hits");
    let mut two = track("/two/A/01.mp3", "Two", "Artist", "Hits Deluxe");
    for entry in [&mut one, &mut two] {
        if let MediaMetadata::Music(metadata) = &mut entry.metadata {
            metadata.mb_album_id = Some("mb-album-1".to_string());
        }
    }
    let index = build(&[one.clone(), two], &[scan_dir("/one"), scan_dir("/two")]);
    assert_eq!(index.albums().len(), 1);
    assert_eq!(index.albums()[0].song_count, 2);
    assert_eq!(index.albums()[0].mb_album_id.as_deref(), Some("mb-album-1"));
    assert_eq!(index.folders().len(), 2);
    assert_eq!(index.folders()[0].id, 1);
    assert_eq!(index.folders()[1].id, 2);
}

#[test]
fn album_spanning_two_folders_matches_both_folder_filters() {
    let mut one = track("/one/A/01.mp3", "One", "Artist", "Hits");
    let mut two = track("/two/A/01.mp3", "Two", "Artist", "Hits Deluxe");
    for entry in [&mut one, &mut two] {
        if let MediaMetadata::Music(metadata) = &mut entry.metadata {
            metadata.mb_album_id = Some("mb-album-1".to_string());
        }
    }
    let index = build(&[one.clone(), two], &[scan_dir("/one"), scan_dir("/two")]);
    assert_eq!(index.albums().len(), 1);
    for folder_id in [1_u32, 2] {
        let albums = index.album_list(AlbumListQuery {
            list_type: AlbumListType::Newest,
            offset: 0,
            size: 10,
            music_folder_id: Some(folder_id),
            from_year: None,
            to_year: None,
            genre: None,
            seed: 0,
        });
        assert_eq!(albums.len(), 1, "folder {folder_id}");
        assert_eq!(index.albums()[albums[0]].name.as_ref(), "Hits");
        let top: Vec<&str> = index
            .top_level_artists(Some(folder_id))
            .iter()
            .flat_map(|group| group.artist_ids.iter())
            .map(|id| index.artists()[*id].name.as_ref())
            .collect();
        assert_eq!(top, vec!["Artist"], "folder {folder_id}");
        let found = index.search3(&SearchQuery {
            query: "",
            artist_offset: 0,
            artist_count: 20,
            album_offset: 0,
            album_count: 20,
            song_offset: 0,
            song_count: 20,
            music_folder_id: Some(folder_id),
        });
        assert_eq!(found.albums.total, 1, "folder {folder_id}");
        assert_eq!(found.artists.total, 1, "folder {folder_id}");
    }
}

#[test]
fn ignored_articles_and_explicit_sort_letters() {
    assert_eq!(index_letter("The Beatles", ARTICLES), 'B');
    assert_eq!(index_letter("Die Toten Hosen", ARTICLES), 'T');
    assert_eq!(index_letter("10cc", ARTICLES), '#');
    let mut zed = track("/lib/z/01.mp3", "One", "ZZZ Band", "Zed");
    if let MediaMetadata::Music(metadata) = &mut zed.metadata {
        metadata.album_artist_sort = Some("Alpha Band".to_string());
    }
    let entries = vec![
        track("/lib/b/01.mp3", "One", "The Beatles", "Abbey"),
        track("/lib/t/01.mp3", "One", "Die Toten Hosen", "auf dem Kreuzzug"),
        zed,
    ];
    let index = build(&entries, &[scan_dir("/lib")]);
    assert_eq!(artist_named(&index, "The Beatles").index_letter, 'B');
    assert_eq!(artist_named(&index, "Die Toten Hosen").index_letter, 'T');
    assert_eq!(artist_named(&index, "ZZZ Band").index_letter, 'A');
    let letters: Vec<char> = index.top_level_artists(None).iter().map(|group| group.letter).collect();
    assert_eq!(letters, vec!['A', 'B', 'T']);
}

#[test]
fn search_ignores_accents_and_empty_query_pages_everything() {
    fn query(text: &str, song_offset: usize, song_count: usize) -> SearchQuery<'_> {
        SearchQuery {
            query: text,
            artist_offset: 0,
            artist_count: 20,
            album_offset: 0,
            album_count: 20,
            song_offset,
            song_count,
            music_folder_id: None,
        }
    }
    let entries = vec![
        track("/lib/b/01.mp3", "Cafe del Mar", "Plain Artist", "First"),
        entry(
            "/lib/b/02.mp3",
            MusicMetadata {
                title: "Café del Mar".to_string(),
                artist: "Beyoncé".to_string(),
                album: "Second".to_string(),
                album_artist: Some("Beyoncé".to_string()),
                ..MusicMetadata::default()
            },
        ),
        track("/lib/b/03.mp3", "Other", "Someone Else", "Third"),
    ];
    let index = build(&entries, &[scan_dir("/lib")]);
    let by_artist = index.search3(&query("beyonce", 0, 20));
    assert_eq!(by_artist.songs.total, 1);
    assert_eq!(index.tracks()[by_artist.songs.items[0]].title.as_ref(), "Café del Mar");
    let by_title = index.search3(&query("cafe", 0, 20));
    assert_eq!(by_title.songs.total, 2);
    let everything = index.search3(&query("", 1, 2));
    assert_eq!(everything.songs.total, 3);
    assert_eq!(everything.songs.items.len(), 2);
    assert_eq!(everything.albums.total, 3);
    let quoted = index.search3(&query("\"\"", 0, 20));
    assert_eq!(quoted.songs.total, 3);
    assert_eq!(quoted.artists.total, 3);
}

#[test]
fn restricted_album_search_sorts_by_view_album_name() {
    use super::{PositionSet, VisibleSets};
    let entries =
        vec![track("/lib/a/01.mp3", "One", "Artist A", "Alpha"), track("/lib/b/01.mp3", "Two", "Artist B", "Beta")];
    let index = build(&entries, &[scan_dir("/lib")]);
    let alpha = index.albums().iter().position(|album| album.name.as_ref() == "Alpha").expect("alpha album");
    let beta = index.albums().iter().position(|album| album.name.as_ref() == "Beta").expect("beta album");
    // The view names invert the global order: Beta shows as Gamma,
    // Alpha as Zeta, so the restricted page must list Beta first.
    let mut view_names: Vec<Arc<str>> = index.albums().iter().map(|album| Arc::clone(&album.name)).collect();
    view_names[alpha] = Arc::from("Zeta");
    view_names[beta] = Arc::from("Gamma");
    let visible = VisibleSets {
        tracks: &PositionSet::from([0, 1]),
        albums: &PositionSet::from([alpha, beta]),
        artists: &PositionSet::from([0, 1]),
        album_search: None,
        track_search: None,
        album_names: Some(&view_names),
    };
    let query = SearchQuery {
        query: "",
        artist_offset: 0,
        artist_count: 0,
        album_offset: 0,
        album_count: 20,
        song_offset: 0,
        song_count: 0,
        music_folder_id: None,
    };
    let restricted = index.search3_filtered(&query, Some(&visible));
    assert_eq!(restricted.albums.items, vec![beta, alpha], "restricted search sorts by the view album name");
    let global = index.search3(&query);
    assert_eq!(global.albums.items, vec![alpha, beta], "the global search keeps the global order");

    let one_page = SearchQuery { album_offset: 0, album_count: 1, ..query };
    let restricted_page = index.search3_filtered(&one_page, Some(&visible));
    assert_eq!(restricted_page.albums.items, vec![beta], "the one-item restricted page returns Beta first");
    assert_eq!(restricted_page.albums.total, 2);
    let global_page = index.search3(&one_page);
    assert_eq!(global_page.albums.items, vec![alpha], "the one-item global page returns Alpha first");
    assert_eq!(global_page.albums.total, 2);
}

#[test]
fn search3_filtered_folder_filter_uses_visible_tracks_only() {
    use super::{PositionSet, VisibleSets};
    let entries =
        vec![track("/one/A/01.mp3", "One", "Artist", "Hits"), track("/two/A/01.mp3", "Two", "Artist", "Hits")];
    let index = build(&entries, &[scan_dir("/one"), scan_dir("/two")]);
    assert_eq!(index.albums().len(), 1);
    assert_eq!(index.folders().len(), 2);
    let folder_one_track =
        index.tracks().iter().position(|track| track.path.as_ref() == "/one/A/01.mp3").expect("folder one track");
    let visible = VisibleSets {
        tracks: &PositionSet::from([folder_one_track]),
        albums: &PositionSet::from([0]),
        artists: &PositionSet::from([0]),
        album_search: None,
        track_search: None,
        album_names: None,
    };
    let hidden_folder = SearchQuery {
        query: "",
        artist_offset: 0,
        artist_count: 20,
        album_offset: 0,
        album_count: 20,
        song_offset: 0,
        song_count: 20,
        music_folder_id: Some(2),
    };
    let restricted = index.search3_filtered(&hidden_folder, Some(&visible));
    assert_eq!((restricted.artists.total, restricted.albums.total, restricted.songs.total), (0, 0, 0));

    let visible_folder = SearchQuery { music_folder_id: Some(1), ..hidden_folder };
    let restricted = index.search3_filtered(&visible_folder, Some(&visible));
    assert_eq!((restricted.artists.total, restricted.albums.total, restricted.songs.total), (1, 1, 1));
}

#[test]
fn album_list_filtered_folder_filter_uses_visible_tracks_only() {
    use super::PositionSet;
    let entries =
        vec![track("/one/A/01.mp3", "One", "Artist", "Hits"), track("/two/A/01.mp3", "Two", "Artist", "Hits")];
    let index = build(&entries, &[scan_dir("/one"), scan_dir("/two")]);
    assert_eq!(index.albums().len(), 1);
    let folder_one_track =
        index.tracks().iter().position(|track| track.path.as_ref() == "/one/A/01.mp3").expect("folder one track");
    let query = AlbumListQuery {
        list_type: AlbumListType::Newest,
        offset: 0,
        size: 10,
        music_folder_id: Some(2),
        from_year: None,
        to_year: None,
        genre: None,
        seed: 0,
    };
    let albums = index.album_list_filtered(query, Some(&PositionSet::from([folder_one_track])));
    assert_eq!(albums.len(), 0);
    let query = AlbumListQuery { music_folder_id: Some(1), ..query };
    let albums = index.album_list_filtered(query, Some(&PositionSet::from([folder_one_track])));
    assert_eq!(albums.len(), 1);
}

#[test]
fn by_year_reversed_range_sorts_descending() {
    let mut entries = Vec::new();
    for (year, album) in [(1999_u32, "Old"), (2005, "Mid"), (2010, "New")] {
        let mut item = track(&format!("/lib/a/{album}.mp3"), "One", "Artist", album);
        if let MediaMetadata::Music(metadata) = &mut item.metadata {
            metadata.year = Some(year);
        }
        entries.push(item);
    }
    let index = build(&entries, &[scan_dir("/lib")]);
    let years_of = |ids: &[usize]| ids.iter().map(|album_id| index.albums()[*album_id].year).collect::<Vec<_>>();
    let descending = index.album_list(AlbumListQuery {
        list_type: AlbumListType::ByYear,
        offset: 0,
        size: 10,
        music_folder_id: None,
        from_year: Some(2010),
        to_year: Some(1999),
        genre: None,
        seed: 0,
    });
    assert_eq!(years_of(&descending), vec![Some(2010), Some(2005), Some(1999)]);
    let ascending = index.album_list(AlbumListQuery {
        list_type: AlbumListType::ByYear,
        offset: 0,
        size: 10,
        music_folder_id: None,
        from_year: Some(1999),
        to_year: Some(2010),
        genre: None,
        seed: 0,
    });
    assert_eq!(years_of(&ascending), vec![Some(1999), Some(2005), Some(2010)]);
}

#[test]
fn random_album_list_is_deterministic_per_seed() {
    let entries: Vec<MetadataCacheEntry> = (0..6)
        .map(|number| track(&format!("/lib/a/{number}.mp3"), "One", "Artist", &format!("Album {number}")))
        .collect();
    let index = build(&entries, &[scan_dir("/lib")]);
    let random_query = |seed: u64| AlbumListQuery {
        list_type: AlbumListType::Random,
        offset: 0,
        size: 10,
        music_folder_id: None,
        from_year: None,
        to_year: None,
        genre: None,
        seed,
    };
    let first = index.album_list(random_query(42));
    let second = index.album_list(random_query(42));
    assert_eq!(first, second);
    assert_eq!(first.len(), 6);
    let mut sorted = first.clone();
    sorted.sort_unstable();
    assert_eq!(sorted, vec![0, 1, 2, 3, 4, 5]);
    assert_ne!(first, index.album_list(random_query(7)));
}

#[test]
fn folder_tree_links_parents_children_and_tracks() {
    let entries = vec![
        track("/lib/ArtistA/Album1/01.mp3", "One", "ArtistA", "Album1"),
        track("/lib/ArtistA/Album1/02.mp3", "Two", "ArtistA", "Album1"),
        track("/lib/top.mp3", "Top", "ArtistA", "Album1"),
    ];
    let index = build(&entries, &[scan_dir("/lib")]);
    assert_eq!(index.folders().len(), 1);
    assert_eq!(index.folders()[0].id, 1);
    let root = index.root_dir(1).expect("root dir");
    assert_eq!(root.name.as_ref(), "lib");
    assert_eq!(root.parent_id, None);
    assert!(root.id.starts_with("dr-"));
    assert_eq!(root.track_ids.len(), 1);
    assert_eq!(root.child_dir_ids.len(), 1);
    let artist_dir = &index.dirs()[root.child_dir_ids[0]];
    assert_eq!(artist_dir.name.as_ref(), "ArtistA");
    let album_dir = &index.dirs()[artist_dir.child_dir_ids[0]];
    assert_eq!(album_dir.name.as_ref(), "Album1");
    assert_eq!(album_dir.parent_id, Some(artist_dir_index(&index, "ArtistA")));
    assert_eq!(album_dir.track_ids.len(), 2);
    let top_level = index.top_level_index(1);
    assert_eq!(top_level.groups.len(), 1);
    assert_eq!(top_level.groups[0].letter, 'A');
    assert_eq!(top_level.groups[0].dir_ids.len(), 1);
    assert_eq!(top_level.track_ids, root.track_ids);
}

#[test]
fn overlapping_folders_keep_separate_directory_nodes() {
    let entries = vec![
        track("/music/archive/Top.mp3", "Top", "Artist", "Album"),
        track("/music/archive/sub/Deep.mp3", "Deep", "Artist", "Album"),
    ];
    let dirs = vec![
        scan_dir("/music"),
        MusicScanDir {
            path: "/music/archive".to_string(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: false,
            name_pattern: String::new(),
        },
    ];
    let index = build(&entries, &dirs);
    assert_eq!(index.folders().len(), 2);
    let music_root = index.root_dir(1).expect("music root dir");
    let archive_root = index.root_dir(2).expect("archive root dir");
    assert_eq!(archive_root.child_dir_ids.len(), 0, "non-recursive folder must not list sub");
    assert_eq!(archive_root.track_ids.len(), 1);
    assert_eq!(index.tracks()[archive_root.track_ids[0]].title.as_ref(), "Top");
    assert_eq!(music_root.child_dir_ids.len(), 1);
    let archive_in_music = &index.dirs()[music_root.child_dir_ids[0]];
    assert_ne!(archive_in_music.id, archive_root.id, "shared path gets one node per folder");
    assert_eq!(archive_in_music.child_dir_ids.len(), 1);
    let sub = &index.dirs()[archive_in_music.child_dir_ids[0]];
    assert_eq!(sub.name.as_ref(), "sub");
    assert_eq!(sub.track_ids.len(), 1);
    assert_eq!(index.tracks()[sub.track_ids[0]].title.as_ref(), "Deep");
    let expected_music_id = format!("dr-{}", blake3::hash(b"/music").to_hex().chars().take(16).collect::<String>());
    assert_eq!(music_root.id.as_ref(), expected_music_id, "unambiguous paths keep their existing id");
}

#[test]
fn overlapping_folder_dir_id_stays_stable_when_sibling_gains_a_track() {
    let dirs = vec![
        scan_dir("/music"),
        MusicScanDir {
            path: "/music/archive".to_string(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: false,
            name_pattern: String::new(),
        },
    ];
    let deep_only = build(&[track("/music/archive/sub/Deep.mp3", "Deep", "Artist", "Album")], &dirs);
    let music_root = deep_only.root_dir(1).expect("music root dir");
    assert_eq!(music_root.child_dir_ids.len(), 1);
    let archive_before = &deep_only.dirs()[music_root.child_dir_ids[0]];
    assert_eq!(archive_before.path.as_ref(), "/music/archive");
    let archive_id_before = archive_before.id.clone();

    let both = build(
        &[
            track("/music/archive/Top.mp3", "Top", "Artist", "Album"),
            track("/music/archive/sub/Deep.mp3", "Deep", "Artist", "Album"),
        ],
        &dirs,
    );
    let music_root_after = both.root_dir(1).expect("music root dir after");
    let archive_after = &both.dirs()[music_root_after.child_dir_ids[0]];
    assert_eq!(archive_after.path.as_ref(), "/music/archive");
    assert_eq!(archive_after.id, archive_id_before, "parent dir id must not change when archive gains Top.mp3");
    assert!(both.dir(archive_after.id.as_ref()).is_some(), "old getMusicDirectory id still resolves");
}

fn artist_dir_index(index: &MusicIndex, name: &str) -> usize {
    index.dirs().iter().position(|dir| dir.name.as_ref() == name).expect("dir fixture")
}

#[test]
fn holder_generation_guard_drops_older_rebuild() {
    let entries =
        vec![track("/lib/a/01.mp3", "One", "Artist", "Album"), track("/lib/a/02.mp3", "Two", "Artist", "Album")];
    let dirs = vec![scan_dir("/lib")];
    let holder = MusicIndexHolder::new();
    assert_eq!(holder.track_count(), 0);
    let older = holder.begin_rebuild();
    let newer = holder.begin_rebuild();
    assert!(holder.publish(newer, build(&entries, &dirs)));
    assert_eq!(holder.track_count(), 2);
    assert!(!holder.publish(older, MusicIndex::empty()));
    assert_eq!(holder.track_count(), 2);
    assert!(!holder.is_scanning());
    holder.scan_started();
    assert!(holder.is_scanning());
    holder.scan_finished();
    assert!(!holder.is_scanning());
}

#[test]
fn holder_scan_counter_tracks_overlapping_scans_and_saturates() {
    let holder = MusicIndexHolder::new();
    assert!(!holder.is_scanning());
    holder.scan_finished();
    assert!(!holder.is_scanning());
    holder.scan_started();
    holder.scan_started();
    assert!(holder.is_scanning());
    holder.scan_finished();
    assert!(holder.is_scanning());
    holder.scan_finished();
    assert!(!holder.is_scanning());
    holder.scan_finished();
    assert!(!holder.is_scanning());
}

#[test]
fn scan_guard_counts_finished_on_drop() {
    let holder = MusicIndexHolder::new();
    assert!(!holder.is_scanning());
    {
        let _guard = holder.scan_started_guard();
        assert!(holder.is_scanning());
        {
            let _second = holder.scan_started_guard();
            assert!(holder.is_scanning());
        }
        assert!(holder.is_scanning(), "outer scan still counted");
    }
    assert!(!holder.is_scanning(), "dropped guards count finished");
}

#[test]
fn holder_listener_reset_clears_only_listener_scans() {
    let holder = MusicIndexHolder::new();
    assert!(!holder.is_scanning());
    holder.listener_scan_started();
    assert!(holder.is_scanning());
    holder.reset_listener_scans();
    assert!(!holder.is_scanning());
    holder.listener_scan_started();
    holder.scan_started();
    assert!(holder.is_scanning());
    holder.reset_listener_scans();
    assert!(holder.is_scanning());
    holder.scan_finished();
    assert!(!holder.is_scanning());
    holder.listener_scan_started();
    holder.listener_scan_finished();
    assert!(!holder.is_scanning());
    holder.listener_scan_finished();
    assert!(!holder.is_scanning());
}

#[test]
fn album_tracks_and_artist_albums_use_sort_orders() {
    let mut entries = Vec::new();
    for (number, title, disc, track_number) in [(1_u32, "B", 1_u32, 2_u32), (2, "A", 1, 1), (3, "C", 2, 1)] {
        let mut item = track(&format!("/lib/a/{number}.mp3"), title, "Artist", "Main");
        if let MediaMetadata::Music(metadata) = &mut item.metadata {
            metadata.disc = Some(disc);
            metadata.track = Some(track_number);
        }
        entries.push(item);
    }
    let mut newer = track("/lib/a/z.mp3", "One", "Artist", "Zed");
    if let MediaMetadata::Music(metadata) = &mut newer.metadata {
        metadata.year = Some(2005);
    }
    entries.push(newer);
    let mut older = track("/lib/a/y.mp3", "One", "Artist", "Alpha");
    if let MediaMetadata::Music(metadata) = &mut older.metadata {
        metadata.year = Some(1999);
    }
    entries.push(older);
    let index = build(&entries, &[scan_dir("/lib")]);
    let main = index.albums().iter().find(|album| album.name.as_ref() == "Main").expect("main album");
    let titles: Vec<&str> = index.tracks_of_album(&main.id).iter().map(|i| index.tracks()[*i].title.as_ref()).collect();
    assert_eq!(titles, vec!["A", "B", "C"]);
    let artist = artist_named(&index, "Artist");
    let names: Vec<&str> =
        index.albums_of_artist(&artist.id).iter().map(|i| index.albums()[*i].name.as_ref()).take(2).collect();
    assert_eq!(names, vec!["Alpha", "Zed"]);
}

#[test]
fn genres_carry_counts_sort_by_name_and_order_albums_by_frequency() {
    let mut first = track("/lib/a/01.mp3", "One", "Artist", "Album");
    let mut second = track("/lib/a/02.mp3", "Two", "Artist", "Album");
    if let MediaMetadata::Music(metadata) = &mut first.metadata {
        metadata.genres = vec!["Rock".to_string(), "Pop".to_string()];
    }
    if let MediaMetadata::Music(metadata) = &mut second.metadata {
        metadata.genres = vec!["Rock".to_string()];
    }
    let index = build(&[first, second], &[scan_dir("/lib")]);
    let names: Vec<&str> = index.genres().iter().map(|genre| genre.name.as_ref()).collect();
    assert_eq!(names, vec!["Pop", "Rock"]);
    let rock = index.genre_by_name("rock").expect("rock genre");
    assert_eq!(rock.song_count, 2);
    assert_eq!(rock.album_count, 1);
    let album = &index.albums()[0];
    let album_genres: Vec<&str> = album.genre_ids.iter().map(|genre| index.genres()[*genre].name.as_ref()).collect();
    assert_eq!(album_genres, vec!["Rock", "Pop"]);
}

#[test]
fn folder_filter_limits_artists_and_album_lists() {
    let entries = vec![
        track("/one/a/01.mp3", "One", "First Artist", "First"),
        track("/two/b/01.mp3", "Two", "Second Artist", "Second"),
    ];
    let index = build(&entries, &[scan_dir("/one"), scan_dir("/two")]);
    assert_eq!(index.folders().iter().map(|folder| folder.id).collect::<Vec<_>>(), vec![1, 2]);
    let top: Vec<&str> = index
        .top_level_artists(Some(2))
        .iter()
        .flat_map(|group| group.artist_ids.iter())
        .map(|id| index.artists()[*id].name.as_ref())
        .collect();
    assert_eq!(top, vec!["Second Artist"]);
    let albums = index.album_list(AlbumListQuery {
        list_type: AlbumListType::Newest,
        offset: 0,
        size: 10,
        music_folder_id: Some(1),
        from_year: None,
        to_year: None,
        genre: None,
        seed: 0,
    });
    assert_eq!(albums.len(), 1);
    assert_eq!(index.albums()[albums[0]].name.as_ref(), "First");
}

#[test]
fn random_songs_and_genre_songs_cap_at_500() {
    let entries: Vec<MetadataCacheEntry> = (0..501)
        .map(|number| {
            let mut item = track(&format!("/lib/a/{number:03}.mp3"), &format!("T{number:03}"), "Artist", "Album");
            if let MediaMetadata::Music(metadata) = &mut item.metadata {
                metadata.genres = vec!["Rock".to_string()];
            }
            item
        })
        .collect();
    let index = build(&entries, &[scan_dir("/lib")]);
    assert_eq!(index.random_songs(600, None, None, None, None, 9).len(), 500);
    assert_eq!(index.random_songs(5, Some("Jazz"), None, None, None, 9).len(), 0);
    let page = index.songs_by_genre("Rock", 600, 500, None);
    assert_eq!(page.len(), 1);
    assert_eq!(index.tracks()[page[0]].title.as_ref(), "T500");
}

#[test]
fn newest_and_alphabetical_album_lists_follow_their_keys() {
    let mut entries = Vec::new();
    for (album, created, sort) in [("Beta", 100_i64, None), ("Alpha", 300, Some("Zulu")), ("Gamma", 200, None)] {
        let mut item = track(&format!("/lib/a/{album}.mp3"), "One", "Artist", album);
        if let MediaMetadata::Music(metadata) = &mut item.metadata {
            metadata.created = created;
            metadata.album_sort = sort.map(str::to_string);
        }
        entries.push(item);
    }
    let index = build(&entries, &[scan_dir("/lib")]);
    let list_names = |list_type: AlbumListType| {
        index
            .album_list(AlbumListQuery {
                list_type,
                offset: 0,
                size: 10,
                music_folder_id: None,
                from_year: None,
                to_year: None,
                genre: None,
                seed: 0,
            })
            .iter()
            .map(|id| index.albums()[*id].name.to_string())
            .collect::<Vec<_>>()
    };
    assert_eq!(list_names(AlbumListType::Newest), vec!["Alpha", "Gamma", "Beta"]);
    assert_eq!(list_names(AlbumListType::AlphabeticalByName), vec!["Beta", "Gamma", "Alpha"]);
}

#[test]
fn search_folder_filter_applies_before_paging() {
    let entries = vec![
        track("/one/a/01.mp3", "Alpha One", "Band One", "First"),
        track("/two/a/01.mp3", "Alpha Two", "Band Two", "Second"),
        track("/one/a/02.mp3", "Alpha Three", "Band Three", "Third"),
        track("/two/a/02.mp3", "Alpha Four", "Band Four", "Fourth"),
        track("/one/a/03.mp3", "Alpha Five", "Band Five", "Fifth"),
    ];
    let index = build(&entries, &[scan_dir("/one"), scan_dir("/two")]);
    assert_eq!(index.folders().len(), 2);
    let query = |folder: Option<u32>, offset: usize, count: usize| SearchQuery {
        query: "alpha",
        artist_offset: 0,
        artist_count: count,
        album_offset: 0,
        album_count: count,
        song_offset: offset,
        song_count: count,
        music_folder_id: folder,
    };
    // Folder 1 holds three of the five hits. A page of two at offset 2
    // still returns the third hit instead of shrinking.
    let first = index.search3(&query(Some(1), 0, 2));
    assert_eq!(first.songs.total, 3);
    assert_eq!(first.songs.items.len(), 2);
    // The folder filter narrows albums and artists too; an empty
    // query matches everything before the folder cut.
    let everything = index.search3(&SearchQuery {
        query: "",
        artist_offset: 0,
        artist_count: 20,
        album_offset: 0,
        album_count: 20,
        song_offset: 0,
        song_count: 20,
        music_folder_id: Some(1),
    });
    assert_eq!(everything.albums.total, 3);
    assert_eq!(everything.artists.total, 3);
    let rest = index.search3(&query(Some(1), 2, 2));
    assert_eq!(rest.songs.items.len(), 1);
    let titles: Vec<String> = first
        .songs
        .items
        .iter()
        .chain(rest.songs.items.iter())
        .map(|id| index.tracks()[*id].title.to_string())
        .collect();
    assert_eq!(titles, vec!["Alpha Five", "Alpha One", "Alpha Three"]);
    let other = index.search3(&query(Some(2), 0, 20));
    assert_eq!(other.songs.total, 2);
}

#[test]
fn disc_subtitles_keep_their_disc_numbers() {
    let mut entries = Vec::new();
    for (disc, subtitle, title) in [(1_u32, "First Part", "One"), (1, "First Part", "Two"), (3, "Final Part", "Three")]
    {
        let mut item = track(&format!("/lib/a/{title}.mp3"), title, "Artist", "Album");
        if let MediaMetadata::Music(metadata) = &mut item.metadata {
            metadata.disc = Some(disc);
            metadata.disc_subtitle = Some(subtitle.to_string());
        }
        entries.push(item);
    }
    let index = build(&entries, &[scan_dir("/lib")]);
    let album = &index.albums()[0];
    let got: Vec<(u32, String)> =
        album.disc_subtitles.iter().map(|entry| (entry.disc, entry.title.to_string())).collect();
    assert_eq!(got, vec![(1, "First Part".to_string()), (3, "Final Part".to_string())]);
}

#[test]
fn tracks_outside_enabled_roots_are_excluded() {
    let entries = vec![
        track("/lib/a/01.mp3", "Inside", "Artist", "Album"),
        track("/outside/a/01.mp3", "Outside", "Artist", "Album"),
        track("/lib-other/a/01.mp3", "PrefixOnly", "Artist", "Album"),
    ];
    let index = build(&entries, &[scan_dir("/lib")]);
    assert_eq!(index.tracks().len(), 1);
    assert_eq!(index.tracks()[0].title.as_ref(), "Inside");
    assert_eq!(index.tracks()[0].music_folder_id, Some(1));
    let no_roots = build(&entries, &[]);
    assert_eq!(no_roots.tracks().len(), 0);
    assert_eq!(no_roots.albums().len(), 0);
    assert_eq!(no_roots.artists().len(), 0);
    assert_eq!(no_roots.folders().len(), 0);
}

#[test]
fn embedded_cover_prefers_thumbnail_and_folder_cover_keeps_path() {
    let mut embedded = entry(
        "/lib/a/01.mp3",
        MusicMetadata {
            title: "Embedded".to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            album_artist: Some("Artist".to_string()),
            cover_path: Some("/metadata/thumbnails/hash123.jpg".to_string()),
            ..MusicMetadata::default()
        },
    );
    embedded.thumbnail_hash = Some("hash123".to_string());
    let folder = entry(
        "/lib/a/02.mp3",
        MusicMetadata {
            title: "Folder".to_string(),
            artist: "Artist".to_string(),
            album: "Album".to_string(),
            album_artist: Some("Artist".to_string()),
            cover_path: Some("/lib/a/cover.jpg".to_string()),
            ..MusicMetadata::default()
        },
    );
    let index = build(&[embedded, folder], &[scan_dir("/lib")]);
    assert_eq!(index.tracks().len(), 2);
    assert_eq!(
        index.tracks()[0].cover,
        Some(super::MusicCover::Thumbnail(Arc::from("hash123"))),
        "embedded art with a thumbnail hash"
    );
    assert_eq!(
        index.tracks()[1].cover,
        Some(super::MusicCover::Path(Arc::from("/lib/a/cover.jpg"))),
        "folder image without a hash"
    );
}

#[test]
fn deezer_artwork_fills_uncovered_album_track_and_artist_only() {
    use crate::library::{album_cache_key, artist_cache_key, DeezerArtwork};
    use std::collections::HashMap;

    let plain = track("/lib/a/01.mp3", "Song", "Artist", "Album");
    let mut embedded = track("/lib/b/01.mp3", "Embedded", "Other", "EmbeddedAlbum");
    embedded.thumbnail_hash = Some("hash123".to_string());
    if let MediaMetadata::Music(metadata) = &mut embedded.metadata {
        metadata.cover_path = Some("/metadata/thumbnails/hash123.jpg".to_string());
    }
    let solo = track("/lib/c/01.mp3", "Tune", "Solo", "Bare");

    let deezer = DeezerArtwork {
        albums: HashMap::from([
            (album_cache_key("Artist", "Album"), "dz-album.jpg".to_string()),
            (album_cache_key("Other", "EmbeddedAlbum"), "dz-other.jpg".to_string()),
        ]),
        artists: HashMap::from([(artist_cache_key("Solo"), "dz-solo.jpg".to_string())]),
        folders: HashMap::new(),
    };

    let index = MusicIndex::build_with_deezer(&[plain, embedded, solo], &[scan_dir("/lib")], ARTICLES, &deezer);
    assert_eq!(index.tracks().len(), 3);
    assert_eq!(
        index.tracks()[0].cover,
        Some(super::MusicCover::Deezer(Arc::from("dz-album.jpg"))),
        "track without art gets the Deezer album cover"
    );
    assert_eq!(
        index.tracks()[1].cover,
        Some(super::MusicCover::Thumbnail(Arc::from("hash123"))),
        "embedded art always wins over Deezer"
    );
    assert_eq!(index.tracks()[2].cover, None, "no Deezer entry means no cover");

    let album = index.albums().iter().find(|album| album.name.as_ref() == "Album").expect("album fixture");
    assert_eq!(album.cover, Some(super::MusicCover::Deezer(Arc::from("dz-album.jpg"))));
    let embedded_album =
        index.albums().iter().find(|album| album.name.as_ref() == "EmbeddedAlbum").expect("embedded album fixture");
    assert_eq!(embedded_album.cover, Some(super::MusicCover::Thumbnail(Arc::from("hash123"))));

    assert_eq!(artist_named(&index, "Artist").cover, Some(super::MusicCover::Deezer(Arc::from("dz-album.jpg"))));
    assert_eq!(artist_named(&index, "Solo").cover, Some(super::MusicCover::Deezer(Arc::from("dz-solo.jpg"))));
}

fn rule_c_track(path: &str, title: &str, album: &str) -> MetadataCacheEntry {
    use crate::library::UNKNOWN_ARTIST;
    entry(
        path,
        MusicMetadata {
            title: title.to_string(),
            artist: UNKNOWN_ARTIST.to_string(),
            album_artist: Some(UNKNOWN_ARTIST.to_string()),
            album: album.to_string(),
            artists: vec![UNKNOWN_ARTIST.to_string()],
            album_artists: vec![UNKNOWN_ARTIST.to_string()],
            ..MusicMetadata::default()
        },
    )
}

#[test]
fn resolved_artist_folder_groups_tracks_under_the_folder_artist_and_hit_albums() {
    use crate::library::{folder_cache_key, FolderDecision, FolderRole};
    use std::{
        collections::{BTreeMap, HashMap},
        path::Path,
    };

    let entries = vec![
        rule_c_track("/lib/DarioMoreno/Away.mp3", "Away", "Dario Moreno"),
        rule_c_track("/lib/DarioMoreno/Canim.mp3", "Canim", "Dario Moreno"),
    ];
    let decision = FolderDecision {
        role: FolderRole::Artist,
        artist: Some("Dario Moreno".to_string()),
        track_albums: BTreeMap::from([
            ("Away.mp3".to_string(), "First Album".to_string()),
            ("Canim.mp3".to_string(), "Second Album".to_string()),
        ]),
        fingerprint: "fp".to_string(),
        updated_at: 1,
    };
    let deezer = crate::library::DeezerArtwork {
        folders: HashMap::from([(folder_cache_key(Path::new("/lib"), Path::new("DarioMoreno")), decision)]),
        ..Default::default()
    };
    let index = MusicIndex::build_with_deezer(&entries, &[scan_dir("/lib")], ARTICLES, &deezer);
    assert_eq!(index.artists().len(), 1);
    assert_eq!(index.artists()[0].name.as_ref(), "Dario Moreno");
    let mut album_names: Vec<&str> = index.albums().iter().map(|album| album.name.as_ref()).collect();
    album_names.sort_unstable();
    assert_eq!(album_names, vec!["First Album", "Second Album"]);
    let away = index.tracks().iter().find(|track| track.title.as_ref() == "Away").expect("away track");
    assert_eq!(away.album_name.as_ref(), "First Album");
    let album = index.albums().iter().find(|album| album.name.as_ref() == "First Album").expect("first album");
    assert_eq!(index.artists()[album.album_artist_id].name.as_ref(), "Dario Moreno");
}

#[test]
fn resolved_album_folder_keeps_the_album_and_takes_the_hit_album_artist() {
    use crate::library::{folder_cache_key, FolderDecision, FolderRole, UNKNOWN_ARTIST};
    use std::{collections::HashMap, path::Path};

    let entries = vec![rule_c_track("/lib/Derleme/Alpha.mp3", "Alpha", "Derleme")];
    let decision = FolderDecision {
        role: FolderRole::Album,
        artist: Some("Various Artists".to_string()),
        track_albums: std::collections::BTreeMap::new(),
        fingerprint: "fp".to_string(),
        updated_at: 1,
    };
    let deezer = crate::library::DeezerArtwork {
        folders: HashMap::from([(folder_cache_key(Path::new("/lib"), Path::new("Derleme")), decision)]),
        ..Default::default()
    };
    let index = MusicIndex::build_with_deezer(&entries, &[scan_dir("/lib")], ARTICLES, &deezer);
    assert_eq!(index.albums().len(), 1);
    assert_eq!(index.albums()[0].name.as_ref(), "Derleme");
    assert_eq!(index.artists()[index.albums()[0].album_artist_id].name.as_ref(), "Various Artists");
    assert!(index.artists().iter().any(|artist| artist.name.as_ref() == UNKNOWN_ARTIST));
    assert_eq!(index.tracks()[0].album_name.as_ref(), "Derleme");
}

#[test]
fn pattern_root_keeps_pattern_names_even_with_a_stored_folder_decision() {
    use crate::library::{folder_cache_key, FolderDecision, FolderRole, UNKNOWN_ARTIST};
    use std::{collections::HashMap, path::Path};

    let entries = vec![
        rule_c_track("/pattern/DarioMoreno/Away.mp3", "Away", "Dario Moreno"),
        rule_c_track("/pattern/DarioMoreno/Canim.mp3", "Canim", "Dario Moreno"),
    ];
    let decision = FolderDecision {
        role: FolderRole::Artist,
        artist: Some("Dario Moreno".to_string()),
        track_albums: std::collections::BTreeMap::from([
            ("Away.mp3".to_string(), "First Album".to_string()),
            ("Canim.mp3".to_string(), "Second Album".to_string()),
        ]),
        fingerprint: "fp".to_string(),
        updated_at: 1,
    };
    let deezer = crate::library::DeezerArtwork {
        folders: HashMap::from([(folder_cache_key(Path::new("/pattern"), Path::new("DarioMoreno")), decision)]),
        ..Default::default()
    };
    let pattern_dir = MusicScanDir { name_pattern: "{artist}/{album}/{title}".to_string(), ..scan_dir("/pattern") };
    let index = MusicIndex::build_with_deezer(&entries, &[pattern_dir], ARTICLES, &deezer);
    assert_eq!(index.artists().len(), 1);
    assert_eq!(index.artists()[0].name.as_ref(), UNKNOWN_ARTIST);
    assert_eq!(index.albums().len(), 1);
    assert_eq!(index.albums()[0].name.as_ref(), "Dario Moreno");
    assert_eq!(index.tracks()[0].album_name.as_ref(), "Dario Moreno");
    assert_eq!(index.tracks()[1].album_name.as_ref(), "Dario Moreno");
}

#[test]
fn native_pathbuf_paths_build_tree_and_title_fallback() {
    let root = std::env::temp_dir().join("tuliprox-music-index-test");
    let album_dir = root.join("Artist").join("Album");
    let track_path = album_dir.join("My Song.mp3").to_string_lossy().into_owned();
    let mut item = track(&track_path, "", "Artist", "Album");
    if let MediaMetadata::Music(metadata) = &mut item.metadata {
        metadata.title = String::new();
    }
    let index = build(&[item], &[scan_dir(&root.to_string_lossy())]);
    assert_eq!(index.tracks().len(), 1);
    assert_eq!(index.tracks()[0].title.as_ref(), "My Song");
    let root_dir = index.root_dir(1).expect("root dir");
    assert_eq!(root_dir.path.as_ref(), root.to_string_lossy().as_ref());
    assert_eq!(root_dir.track_ids.len(), 0);
    assert_eq!(root_dir.child_dir_ids.len(), 1);
    let artist_dir = &index.dirs()[root_dir.child_dir_ids[0]];
    assert_eq!(artist_dir.path.as_ref(), root.join("Artist").to_string_lossy().as_ref());
    let album_entry = &index.dirs()[artist_dir.child_dir_ids[0]];
    assert_eq!(album_entry.path.as_ref(), album_dir.to_string_lossy().as_ref());
    assert_eq!(album_entry.track_ids.len(), 1);
}

#[test]
fn inferred_album_artist_reuses_track_artist_id() {
    let mut item = track("/lib/a/01.mp3", "One", "Artist", "Album");
    if let MediaMetadata::Music(metadata) = &mut item.metadata {
        metadata.mb_artist_id = Some("mb-artist".to_string());
        metadata.mb_album_artist_id = None;
    }
    let index = build(&[item], &[scan_dir("/lib")]);
    assert_eq!(index.artists().len(), 1);
    let artist = &index.artists()[0];
    assert_eq!(artist.name.as_ref(), "Artist");
    assert_eq!(artist.mb_artist_id.as_deref(), Some("mb-artist"));
    assert!(artist.is_album_artist);
    assert_eq!(index.tracks()[0].album_artist_ids, index.tracks()[0].artist_ids);
    assert_eq!(index.albums()[0].album_artist_id, index.tracks()[0].artist_ids[0]);
}

#[test]
fn explicit_distinct_album_artist_stays_separate() {
    let mut item = track("/lib/a/01.mp3", "One", "Artist", "Album");
    if let MediaMetadata::Music(metadata) = &mut item.metadata {
        metadata.mb_artist_id = Some("mb-artist".to_string());
        metadata.album_artist = Some("Other".to_string());
        metadata.album_artists = vec!["Other".to_string()];
        metadata.mb_album_artist_id = Some("mb-other".to_string());
    }
    let index = build(&[item], &[scan_dir("/lib")]);
    assert_eq!(index.artists().len(), 2);
    assert_eq!(artist_named(&index, "Other").mb_artist_id.as_deref(), Some("mb-other"));
    assert_eq!(artist_named(&index, "Artist").mb_artist_id.as_deref(), Some("mb-artist"));
    assert_ne!(index.tracks()[0].artist_ids[0], index.tracks()[0].album_artist_ids[0]);
}

#[test]
fn album_links_every_credited_album_artist() {
    let mut item = track("/lib/a/01.mp3", "One", "Artist", "Album");
    if let MediaMetadata::Music(metadata) = &mut item.metadata {
        metadata.album_artists = vec!["Artist A".to_string(), "Artist B".to_string()];
        metadata.album_artist = Some("Artist A".to_string());
        metadata.artists = vec!["Artist".to_string()];
    }
    let index = build(&[item], &[scan_dir("/lib")]);
    assert_eq!(index.albums().len(), 1);
    let album = &index.albums()[0];
    assert_eq!(index.artists()[album.album_artist_id].name.as_ref(), "Artist A");
    let linked: Vec<&str> = album.album_artist_ids.iter().map(|id| index.artists()[*id].name.as_ref()).collect();
    assert_eq!(linked, vec!["Artist A", "Artist B"]);
    assert_eq!(artist_named(&index, "Artist A").album_count, 1);
    assert_eq!(artist_named(&index, "Artist B").album_count, 1);
    assert_eq!(artist_named(&index, "Artist A").album_ids, vec![0]);
    assert_eq!(artist_named(&index, "Artist B").album_ids, vec![0]);
}

#[test]
fn holder_older_publish_succeeds_when_newer_never_published() {
    let entries = vec![track("/lib/a/01.mp3", "One", "Artist", "Album")];
    let dirs = vec![scan_dir("/lib")];
    let holder = MusicIndexHolder::new();
    let older = holder.begin_rebuild();
    let newer = holder.begin_rebuild();
    assert!(holder.publish(older, build(&entries, &dirs)));
    assert_eq!(holder.track_count(), 1);
    assert!(holder.publish(newer, MusicIndex::empty()));
    assert_eq!(holder.track_count(), 0);
    assert!(!holder.publish(older, build(&entries, &dirs)));
    assert_eq!(holder.track_count(), 0);
}

#[test]
fn holder_built_at_ms_increases_strictly() {
    let entries = vec![track("/lib/a/01.mp3", "One", "Artist", "Album")];
    let dirs = vec![scan_dir("/lib")];
    let holder = MusicIndexHolder::new();
    let first_gen = holder.begin_rebuild();
    assert!(holder.publish(first_gen, build(&entries, &dirs)));
    let first = holder.built_at_ms();
    assert!(first > 0);
    let second_gen = holder.begin_rebuild();
    assert!(holder.publish(second_gen, build(&entries, &dirs)));
    let second = holder.built_at_ms();
    assert!(second > first, "built_at_ms must increase strictly: first {first} second {second}");
    assert_eq!(holder.load().built_at_ms(), second);
    assert_eq!(holder.load().built_at_ms(), holder.built_at_ms());
}

#[test]
fn holder_scan_status_pairs_scanning_with_the_snapshot_count() {
    let entries =
        vec![track("/lib/a/01.mp3", "One", "Artist", "Album"), track("/lib/a/02.mp3", "Two", "Artist", "Album")];
    let dirs = vec![scan_dir("/lib")];
    let holder = MusicIndexHolder::new();
    assert_eq!(holder.scan_status(), (false, 0));
    let generation = holder.begin_rebuild();
    assert!(holder.publish(generation, build(&entries, &dirs)));
    assert_eq!(holder.scan_status(), (false, 2));
    holder.scan_started();
    assert_eq!(holder.scan_status(), (true, 2));
    holder.scan_finished();
    assert_eq!(holder.scan_status(), (false, 2));
}

#[test]
fn empty_first_root_keeps_second_root_folder_id_stable() {
    let entries = vec![track("/two/a/01.mp3", "One", "Artist", "Album")];
    let index = build(&entries, &[scan_dir("/one"), scan_dir("/two")]);
    assert_eq!(index.folders().len(), 1, "empty roots stay out of the folder list");
    assert_eq!(index.folders()[0].id, 2, "folder id is the scan root position");
    assert_eq!(index.tracks()[0].music_folder_id, Some(2));
    assert!(index.root_dir(2).is_some());
    assert!(index.root_dir(1).is_none());
}

#[test]
fn folder_names_come_from_the_directory_names_and_ids_stay_position_based() {
    let entries =
        vec![track("/one/a/01.mp3", "One", "Artist", "Album"), track("/two/b/01.mp3", "Two", "Artist", "Album")];
    let named = |path: &str, name: &str| MusicScanDir {
        path: path.to_string(),
        name: name.to_string(),
        content_type: LibraryContentType::Music,
        recursive: true,
        name_pattern: String::new(),
    };
    // Without names the folders carry the last path component.
    let unnamed = build(&entries, &[scan_dir("/one"), scan_dir("/two")]);
    assert_eq!(
        unnamed.folders().iter().map(|folder| (folder.id, folder.name.as_ref())).collect::<Vec<_>>(),
        vec![(1, "one"), (2, "two")]
    );
    // With names the folders carry them, at the same position-based ids.
    let with_names = build(&entries, &[named("/one", "First"), named("/two", "Second")]);
    assert_eq!(
        with_names.folders().iter().map(|folder| (folder.id, folder.name.as_ref())).collect::<Vec<_>>(),
        vec![(1, "First"), (2, "Second")]
    );
    assert_eq!(with_names.root_dir(1).expect("root dir").name.as_ref(), "First");
    assert_eq!(with_names.root_dir(2).expect("root dir").name.as_ref(), "Second");
}

#[test]
fn overlapping_roots_assign_longest_match() {
    let entries =
        vec![track("/lib/sub/a/01.mp3", "Deep", "Artist", "Album"), track("/lib/top.mp3", "Top", "Artist", "Album")];
    let index = build(&entries, &[scan_dir("/lib"), scan_dir("/lib/sub")]);
    let deep = index.tracks().iter().find(|track| track.title.as_ref() == "Deep").expect("deep track");
    let top = index.tracks().iter().find(|track| track.title.as_ref() == "Top").expect("top track");
    assert_eq!(deep.music_folder_id, Some(2));
    assert_eq!(top.music_folder_id, Some(1));
}

#[test]
fn duplicate_file_path_entries_build_one_track() {
    let mut first = track("/lib/a/01.mp3", "One", "Artist", "Album");
    let mut second = track("/lib/a/01.mp3", "One Again", "Artist", "Album");
    first.uuid = "uuid-a".to_string();
    second.uuid = "uuid-b".to_string();
    let index = build(&[first, second], &[scan_dir("/lib")]);
    assert_eq!(index.tracks().len(), 1);
}

#[test]
fn folder_filtered_search_includes_track_only_artists() {
    let mut item = track("/one/comp/01.mp3", "Song", "Album Artist", "Hits");
    if let MediaMetadata::Music(metadata) = &mut item.metadata {
        metadata.artist = "Featuring Artist".to_string();
        metadata.artists = vec!["Featuring Artist".to_string()];
        metadata.album_artist = Some("Album Artist".to_string());
        metadata.album_artists = vec!["Album Artist".to_string()];
    }
    let entries = vec![item, track("/two/a/01.mp3", "Other", "Other Artist", "Other Album")];
    let index = build(&entries, &[scan_dir("/one"), scan_dir("/two")]);
    let found = index.search3(&SearchQuery {
        query: "featuring",
        artist_offset: 0,
        artist_count: 20,
        album_offset: 0,
        album_count: 20,
        song_offset: 0,
        song_count: 20,
        music_folder_id: Some(1),
    });
    assert_eq!(found.artists.total, 1);
    assert_eq!(index.artists()[found.artists.items[0]].name.as_ref(), "Featuring Artist");
    assert_eq!(found.songs.total, 1);
}

#[test]
fn album_search_matches_secondary_album_artist() {
    let mut item = track("/lib/a/01.mp3", "One", "Artist", "Album");
    if let MediaMetadata::Music(metadata) = &mut item.metadata {
        metadata.album_artists = vec!["Artist A".to_string(), "Zebra Band".to_string()];
        metadata.album_artist = Some("Artist A".to_string());
    }
    let index = build(&[item], &[scan_dir("/lib")]);
    let found = index.search3(&SearchQuery {
        query: "zebra",
        artist_offset: 0,
        artist_count: 20,
        album_offset: 0,
        album_count: 20,
        song_offset: 0,
        song_count: 20,
        music_folder_id: None,
    });
    assert_eq!(found.albums.total, 1);
    assert_eq!(index.albums()[found.albums.items[0]].name.as_ref(), "Album");
}

#[test]
fn blank_genres_fall_back_to_single_genre() {
    let mut item = track("/lib/a/01.mp3", "One", "Artist", "Album");
    if let MediaMetadata::Music(metadata) = &mut item.metadata {
        metadata.genres = vec![" ".to_string()];
        metadata.genre = Some("Rock".to_string());
    }
    let index = build(&[item], &[scan_dir("/lib")]);
    let rock = index.genre_by_name("rock").expect("rock genre from fallback");
    assert_eq!(rock.song_count, 1);
    assert_eq!(rock.album_count, 1);
}

#[test]
fn disc_less_track_orders_with_disc_one_and_shares_subtitle_default() {
    let mut disc_less_two = track("/lib/a/first-file.mp3", "Alpha", "Artist", "Album");
    let mut disc_one = track("/lib/a/second-file.mp3", "Beta", "Artist", "Album");
    let mut disc_less_one = track("/lib/a/third-file.mp3", "Gamma", "Artist", "Album");
    if let MediaMetadata::Music(metadata) = &mut disc_less_two.metadata {
        metadata.track = Some(2);
        metadata.disc_subtitle = Some("Part".to_string());
    }
    if let MediaMetadata::Music(metadata) = &mut disc_one.metadata {
        metadata.disc = Some(1);
        metadata.track = Some(1);
    }
    if let MediaMetadata::Music(metadata) = &mut disc_less_one.metadata {
        metadata.track = Some(1);
    }
    let index = build(&[disc_less_two, disc_one, disc_less_one], &[scan_dir("/lib")]);
    let titles: Vec<&str> =
        index.tracks_of_album(&index.albums()[0].id).iter().map(|id| index.tracks()[*id].title.as_ref()).collect();
    assert_eq!(titles, vec!["Beta", "Gamma", "Alpha"]);
    assert_eq!(index.albums()[0].disc_subtitles[0].disc, 1);
}

#[test]
fn holder_counters_survive_concurrent_start_and_finish() {
    let holder = Arc::new(MusicIndexHolder::new());
    let mut handles = Vec::new();
    for _ in 0..8 {
        let holder = Arc::clone(&holder);
        handles.push(std::thread::spawn(move || {
            for _ in 0..500 {
                holder.scan_started();
                holder.scan_finished();
                holder.listener_scan_started();
                holder.listener_scan_finished();
            }
        }));
    }
    for handle in handles {
        handle.join().expect("counter thread");
    }
    assert!(!holder.is_scanning(), "every started scan must count finished exactly once");
}

#[test]
fn non_recursive_music_root_excludes_subdirectory_tracks_from_index() {
    let entries = vec![
        track("/music/Top.mp3", "Top", "Artist", "Album"),
        track("/music/sub/Private.mp3", "Private", "Artist", "Album"),
    ];
    let dirs = vec![MusicScanDir {
        path: "/music".to_string(),
        name: String::new(),
        content_type: LibraryContentType::Music,
        recursive: false,
        name_pattern: String::new(),
    }];
    let index = build(&entries, &dirs);
    let paths: Vec<&str> = index.tracks().iter().map(|track| track.path.as_ref()).collect();
    assert_eq!(paths, ["/music/Top.mp3"], "a non-recursive root indexes direct files only");
}

#[test]
fn rebuild_flight_coalesces_triggers_into_one_follow_up() {
    let holder = MusicIndexHolder::new();
    let first = holder.try_begin_rebuild().expect("first flight claims the slot");
    let first_generation = first.generation();
    assert!(holder.try_begin_rebuild().is_none(), "trigger during a run marks dirty only");
    assert!(holder.try_begin_rebuild().is_none(), "repeated triggers still coalesce");
    let follow_up = first.finish().expect("dirty flight hands out one follow-up");
    assert!(follow_up.generation() > first_generation);
    assert!(follow_up.finish().is_none(), "clean flight releases the slot");
    assert!(holder.try_begin_rebuild().is_some(), "slot is free for the next trigger");
}

#[test]
fn older_success_invalidation_preserves_newer_rebuild_retry() {
    // Losing order: the older rebuild finishes and releases the
    // flight, a newer rebuild begins and fails and claims the
    // retry, and only then does the older success invalidate.
    // The newer retry must survive the older invalidation.
    let holder = MusicIndexHolder::new();
    let first = holder.try_begin_rebuild().expect("first flight claims the slot");
    let first_generation = first.generation();
    assert!(first.finish().is_none(), "clean first flight releases the slot");

    let second = holder.try_begin_rebuild().expect("newer flight claims the slot");
    assert!(second.generation() > first_generation);
    assert!(second.finish().is_none(), "clean newer flight releases the slot");
    let retry_claim = holder.claim_rebuild_retry().expect("newer failure claims the retry");

    holder.invalidate_rebuild_retry_for_generation(first_generation);
    assert!(
        holder.release_rebuild_retry(retry_claim),
        "an older success must not cancel a retry a newer rebuild scheduled"
    );
}

#[test]
fn rebuild_retry_claim_coalesces_to_one_pending_timer() {
    let holder = MusicIndexHolder::new();
    let first = holder.claim_rebuild_retry().expect("first failure claims the retry");
    assert_eq!(holder.claim_rebuild_retry(), None, "a second failure must not claim a second timer");
    assert!(!holder.release_rebuild_retry(first + 999), "a foreign retry id cannot release the claim");
    assert!(holder.release_rebuild_retry(first), "the owning timer releases its claim when it fires");
    let second = holder.claim_rebuild_retry().expect("a later failure claims the retry again");
    assert!(second > first);
    let flight = holder.try_begin_rebuild().expect("a successful rebuild claims the flight");
    let generation = flight.generation();
    assert!(flight.finish().is_none(), "clean flight releases the slot");
    holder.invalidate_rebuild_retry_for_generation(generation);
    assert!(!holder.release_rebuild_retry(second), "a successful rebuild invalidates the pending timer");
    assert!(holder.claim_rebuild_retry().is_some(), "invalidation frees the claim for the next failure");
}

#[test]
fn finish_rebuild_cannot_release_a_held_flight() {
    let holder = MusicIndexHolder::new();
    let guard = holder.try_begin_rebuild().expect("first flight claims the slot");
    // A finish with a foreign generation cannot release the slot: a
    // second trigger must coalesce, not claim a second flight.
    assert_eq!(holder.finish_rebuild(guard.generation() + 999), None);
    assert!(holder.try_begin_rebuild().is_none(), "held flight stays claimed");
    drop(guard);
    let guard = holder.try_begin_rebuild().expect("slot frees once the owner drops");
    assert!(guard.finish().is_none(), "clean flight releases the slot");
}

#[test]
fn rebuild_flight_trigger_after_finish_claims_the_slot() {
    // Losing order: the worker finishes first, then the trigger
    // arrives. The trigger must claim the free slot itself instead
    // of stranding dirty work without a worker.
    let holder = MusicIndexHolder::new();
    let first = holder.try_begin_rebuild().expect("first flight claims the slot");
    let first_generation = first.generation();
    assert!(first.finish().is_none(), "clean flight releases the slot");
    let second = holder.try_begin_rebuild().expect("trigger after finish claims the slot");
    let second_generation = second.generation();
    assert!(second_generation > first_generation);
    assert!(holder.try_begin_rebuild().is_none(), "trigger during the run marks dirty only");
    let follow_up = second.finish().expect("dirty flight hands out one follow-up");
    assert!(follow_up.generation() > second_generation);
    assert!(follow_up.finish().is_none(), "clean flight releases the slot");
}

#[test]
fn rebuild_flight_slot_frees_when_the_worker_future_is_dropped_without_finish() {
    let holder = MusicIndexHolder::new();
    // A cancelled or panicked worker drops its guard without ever
    // finishing it. The slot must free on drop instead of wedging
    // every later rebuild.
    {
        let guard = holder.try_begin_rebuild().expect("first flight claims the slot");
        assert!(guard.generation() > 0);
    }
    {
        let guard = holder.try_begin_rebuild().expect("a dropped guard must release the flight slot");
        assert!(holder.try_begin_rebuild().is_none(), "trigger during the run marks dirty only");
        drop(guard);
    }
    let guard = holder.try_begin_rebuild().expect("slot is free after the dirty flight was dropped");
    assert!(guard.finish().is_none(), "a dropped dirty flag must not hand out a stale follow-up");
}

#[test]
fn deezer_job_slot_frees_when_its_guard_drops() {
    let holder = MusicIndexHolder::new();
    assert!(!holder.deezer_job_running(), "no deezer job at rest");
    {
        let guard = holder.try_begin_deezer_job().expect("first job claims the slot");
        assert!(holder.deezer_job_running(), "claimed slot reads as running");
        assert!(holder.try_begin_deezer_job().is_none(), "overlapping trigger skips while a job runs");
        drop(guard);
    }
    assert!(!holder.deezer_job_running(), "dropped guard releases the slot");
    let guard = holder.try_begin_deezer_job().expect("slot is free after the guard dropped");
    drop(guard);
    let other = MusicIndexHolder::new();
    let held = other.try_begin_deezer_job().expect("a second holder claims its own slot");
    assert!(holder.try_begin_deezer_job().is_some(), "holders do not contend on one slot");
    drop(held);
}

#[test]
fn deezer_job_coalesces_triggers_into_one_follow_up() {
    let holder = MusicIndexHolder::new();
    let first = holder.try_begin_deezer_job().expect("first job claims the slot");
    assert!(holder.try_begin_deezer_job().is_none(), "trigger during a job marks dirty only");
    assert!(holder.try_begin_deezer_job().is_none(), "repeated triggers still coalesce");
    let follow_up = first.finish().expect("dirty job hands out one follow-up");
    assert!(holder.deezer_job_running(), "the follow-up job holds the slot");
    assert!(follow_up.finish().is_none(), "clean job releases the slot");
    assert!(!holder.deezer_job_running(), "released slot reads as idle");
    let guard = holder.try_begin_deezer_job().expect("slot is free for the next trigger");
    drop(guard);
}

#[test]
fn deezer_job_slot_frees_when_the_guard_drops_without_finish() {
    let holder = MusicIndexHolder::new();
    {
        let guard = holder.try_begin_deezer_job().expect("first job claims the slot");
        assert!(holder.try_begin_deezer_job().is_none(), "trigger during the job marks dirty only");
        drop(guard);
    }
    assert!(!holder.deezer_job_running(), "dropped guard releases the slot");
    let guard = holder.try_begin_deezer_job().expect("slot is free after the dirty job was dropped");
    assert!(guard.finish().is_none(), "a dropped dirty flag must not hand out a stale follow-up");
}

#[test]
fn rebuild_flight_never_strands_dirty_without_a_worker() {
    for _round in 0..3000 {
        let holder = Arc::new(MusicIndexHolder::new());
        let start = Arc::new(std::sync::Barrier::new(4));
        let mut handles = Vec::new();
        for _ in 0..3 {
            let holder = Arc::clone(&holder);
            let start = Arc::clone(&start);
            handles.push(std::thread::spawn(move || {
                start.wait();
                let _ = holder.try_begin_rebuild();
            }));
        }
        let worker_holder = Arc::clone(&holder);
        let worker_start = Arc::clone(&start);
        let worker = std::thread::spawn(move || {
            worker_start.wait();
            worker_holder.try_begin_rebuild().map(|guard| {
                let generation = guard.generation();
                let follow_up = guard.finish().map(|next| next.generation());
                (generation, follow_up)
            })
        });
        for handle in handles {
            handle.join().expect("trigger thread");
        }
        let _ = worker.join().expect("worker thread");
        // Every guard was finished or dropped by its thread, so the
        // slot is free: a new trigger claims it and a clean finish
        // releases it without a follow-up.
        let guard = holder.try_begin_rebuild().expect("slot is free once every flight drains");
        assert!(guard.finish().is_none(), "drained flight stays clean");
    }
}

#[test]
fn keyed_listener_scans_finish_exactly_once_per_run() {
    let holder = MusicIndexHolder::new();
    assert!(holder.listener_scan_started_key("run-a:1"));
    assert!(!holder.listener_scan_started_key("run-a:1"), "repeated start counts once");
    assert!(holder.listener_scan_started_key("run-b:2"));
    assert!(holder.listener_scan_finished_key("run-a:1"));
    assert!(!holder.listener_scan_finished_key("run-a:1"), "second terminal for one run is ignored");
    assert!(holder.is_scanning(), "run-b still counts after a duplicate terminal for run-a");
    assert!(holder.listener_scan_finished_key("run-b:2"));
    assert!(!holder.is_scanning());
    assert!(holder.listener_scan_started_key("run-c:3"));
    holder.reset_listener_scans();
    assert!(!holder.is_scanning(), "reset drops keyed listener scans");
}

#[test]
fn overrides_win_over_tags_and_custom_cover_wins_over_embedded_art() {
    use crate::library::TrackMetadataOverride;
    use std::collections::BTreeMap;

    let mut embedded = track("/lib/Band/Album/01 - One.mp3", "Tag One", "Tag Artist", "Tag Album");
    embedded.thumbnail_hash = Some("hash123".to_string());
    let folder_art = entry(
        "/lib/Band/Album/02 - Two.mp3",
        MusicMetadata {
            title: "Tag Two".to_string(),
            artist: "Tag Artist".to_string(),
            album: "Tag Album".to_string(),
            album_artist: Some("Tag Artist".to_string()),
            cover_path: Some("/lib/Band/Album/cover.jpg".to_string()),
            ..MusicMetadata::default()
        },
    );
    let overrides: BTreeMap<String, TrackMetadataOverride> = BTreeMap::from([
        (
            "/lib/Band/Album/01 - One.mp3".to_string(),
            TrackMetadataOverride {
                title: Some("Override One".to_string()),
                genres: Some(vec!["Jazz".to_string()]),
                cover_file: Some("tr-custom.jpg".to_string()),
                ..TrackMetadataOverride::default()
            },
        ),
        (
            "/lib/Band/Album/02 - Two.mp3".to_string(),
            TrackMetadataOverride { title: Some("Override Two".to_string()), ..TrackMetadataOverride::default() },
        ),
    ]);
    let index = MusicIndex::build_with_deezer_and_overrides(
        &[embedded, folder_art],
        &[scan_dir("/lib")],
        ARTICLES,
        &crate::library::DeezerArtwork::default(),
        &overrides,
    );
    let one = index.tracks().iter().find(|t| t.path.as_ref() == "/lib/Band/Album/01 - One.mp3").expect("one");
    assert_eq!(one.title.as_ref(), "Override One");
    assert_eq!(
        one.cover,
        Some(super::MusicCover::Custom(Arc::from("tr-custom.jpg"))),
        "custom cover wins over embedded"
    );
    let genre_names: Vec<String> = one.genre_ids.iter().map(|id| index.genres()[*id].name.to_string()).collect();
    assert_eq!(genre_names, vec!["Jazz".to_string()]);
    let two = index.tracks().iter().find(|t| t.path.as_ref() == "/lib/Band/Album/02 - Two.mp3").expect("two");
    assert_eq!(two.title.as_ref(), "Override Two");
    assert_eq!(
        two.cover,
        Some(super::MusicCover::Path(Arc::from("/lib/Band/Album/cover.jpg"))),
        "folder art stays when no custom cover exists"
    );
}

#[test]
fn an_explicitly_empty_genre_override_stays_empty() {
    use crate::library::{DeezerArtwork, MusicBrainzFacts, MusicLookups, TrackMetadataOverride};
    use std::collections::BTreeMap;

    let entries = vec![track("/lib/Band/Album/01 - One.mp3", "One", "Band", "Album")];
    let facts = MusicBrainzFacts::with_album(
        "Band",
        "Album",
        crate::library::AlbumFacts { genre: Some("Pop".to_string()), ..Default::default() },
    );
    let deezer = DeezerArtwork::default();
    let images = crate::library::ArtistImages::default();
    let lookups = MusicLookups { deezer: &deezer, facts: &facts, artist_images: &images };

    let without_override =
        MusicIndex::build_with_lookups(&entries, &[scan_dir("/lib")], ARTICLES, lookups, &BTreeMap::new());
    let filled: Vec<String> = without_override.tracks()[0]
        .genre_ids
        .iter()
        .map(|id| without_override.genres()[*id].name.to_string())
        .collect();
    assert_eq!(filled, vec!["Pop".to_string()], "stored facts fill a track without an override");

    let overrides: BTreeMap<String, TrackMetadataOverride> = BTreeMap::from([(
        "/lib/Band/Album/01 - One.mp3".to_string(),
        TrackMetadataOverride { genres: Some(Vec::new()), ..TrackMetadataOverride::default() },
    )]);
    let index = MusicIndex::build_with_lookups(&entries, &[scan_dir("/lib")], ARTICLES, lookups, &overrides);
    assert_eq!(index.tracks()[0].genre_ids, Vec::<usize>::new(), "explicitly empty stays empty");
    assert_eq!(index.albums()[0].genre_ids, Vec::<usize>::new(), "explicitly empty stays empty");
    assert_eq!(index.genres().len(), 0);
}

#[test]
fn album_cover_prefers_thumbnail_over_deezer_and_custom_over_thumbnail() {
    let deezer_track = entry(
        "/lib/Artist/Album/01.mp3",
        MusicMetadata {
            title: "First".to_string(),
            artist: "Artist".to_string(),
            album_artist: Some("Artist".to_string()),
            album: "Album".to_string(),
            track: Some(1),
            ..MusicMetadata::default()
        },
    );
    let mut thumb_track = entry(
        "/lib/Artist/Album/02.mp3",
        MusicMetadata {
            title: "Second".to_string(),
            artist: "Artist".to_string(),
            album_artist: Some("Artist".to_string()),
            album: "Album".to_string(),
            track: Some(2),
            ..MusicMetadata::default()
        },
    );
    thumb_track.thumbnail_hash = Some("thumb-02".to_string());
    let entries = vec![deezer_track, thumb_track];
    let deezer = crate::library::DeezerArtwork {
        albums: std::collections::HashMap::from([(
            crate::library::track_cache_key("Artist", "First"),
            "deezer.jpg".to_string(),
        )]),
        artists: std::collections::HashMap::new(),
        folders: std::collections::HashMap::new(),
    };
    let dirs = vec![scan_dir("/lib")];
    let index = MusicIndex::build_with_deezer(&entries, &dirs, ARTICLES, &deezer);
    assert_eq!(index.albums().len(), 1);
    assert_eq!(
        index.albums()[0].cover,
        Some(super::MusicCover::Thumbnail(Arc::from("thumb-02"))),
        "embedded art of a later track wins over Deezer art of the first track"
    );

    let overrides = std::collections::BTreeMap::from([(
        "/lib/Artist/Album/02.mp3".to_string(),
        crate::library::TrackMetadataOverride {
            cover_file: Some("custom.png".to_string()),
            ..crate::library::TrackMetadataOverride::default()
        },
    )]);
    let index = MusicIndex::build_with_deezer_and_overrides(&entries, &dirs, ARTICLES, &deezer, &overrides);
    assert_eq!(index.albums().len(), 1);
    assert_eq!(
        index.albums()[0].cover,
        Some(super::MusicCover::Custom(Arc::from("custom.png"))),
        "a custom cover wins over embedded and Deezer art"
    );
}

#[test]
fn artist_cover_prefers_custom_of_later_album_over_deezer_of_earlier_album() {
    let deezer_entry = entry(
        "/lib/Artist/Alpha/01.mp3",
        MusicMetadata {
            title: "Alpha Song".to_string(),
            artist: "Artist".to_string(),
            album_artist: Some("Artist".to_string()),
            album: "Alpha".to_string(),
            track: Some(1),
            year: Some(2000),
            ..MusicMetadata::default()
        },
    );
    let custom_entry = entry(
        "/lib/Artist/Beta/01.mp3",
        MusicMetadata {
            title: "Beta Song".to_string(),
            artist: "Artist".to_string(),
            album_artist: Some("Artist".to_string()),
            album: "Beta".to_string(),
            track: Some(1),
            year: Some(2001),
            ..MusicMetadata::default()
        },
    );
    let entries = vec![deezer_entry, custom_entry];
    let deezer = crate::library::DeezerArtwork {
        albums: std::collections::HashMap::from([(
            crate::library::album_cache_key("Artist", "Alpha"),
            "deezer.jpg".to_string(),
        )]),
        artists: std::collections::HashMap::new(),
        folders: std::collections::HashMap::new(),
    };
    let overrides = std::collections::BTreeMap::from([(
        "/lib/Artist/Beta/01.mp3".to_string(),
        crate::library::TrackMetadataOverride {
            cover_file: Some("custom.png".to_string()),
            ..crate::library::TrackMetadataOverride::default()
        },
    )]);
    let index =
        MusicIndex::build_with_deezer_and_overrides(&entries, &[scan_dir("/lib")], ARTICLES, &deezer, &overrides);
    let artist = artist_named(&index, "Artist");
    assert_eq!(
        artist.cover,
        Some(super::MusicCover::Custom(Arc::from("custom.png"))),
        "the custom cover of the later album wins over Deezer art of the earlier album"
    );
}

#[test]
fn artist_override_moves_untagged_album_out_of_unknown_artist() {
    use crate::library::UNKNOWN_ARTIST;
    let entries = vec![rule_c_track("/lib/DarioMoreno/Canim.mp3", "Canim", "Dario Moreno")];
    let overrides = std::collections::BTreeMap::from([(
        "/lib/DarioMoreno/Canim.mp3".to_string(),
        crate::library::TrackMetadataOverride {
            artist: Some("Dario Moreno".to_string()),
            ..crate::library::TrackMetadataOverride::default()
        },
    )]);
    let index = MusicIndex::build_with_deezer_and_overrides(
        &entries,
        &[scan_dir("/lib")],
        ARTICLES,
        &crate::library::DeezerArtwork::default(),
        &overrides,
    );
    let dario = artist_named(&index, "Dario Moreno");
    assert_eq!(dario.album_count, 1);
    assert!(dario.is_album_artist);
    assert!(!index.artists().iter().any(|artist| artist.name.as_ref() == UNKNOWN_ARTIST));
}

#[test]
fn artist_override_follows_pattern_derived_album_artist() {
    let path = "/pattern/Album Folder/Artist Folder/Song.mp3";
    let entries = vec![entry(
        path,
        MusicMetadata {
            title: "Song".to_string(),
            artist: "Artist Folder".to_string(),
            album_artist: Some("Artist Folder".to_string()),
            album: "Album Folder".to_string(),
            artists: vec!["Artist Folder".to_string()],
            album_artists: vec!["Artist Folder".to_string()],
            source: crate::library::MetadataSource::EmbeddedTags,
            ..MusicMetadata::default()
        },
    )];
    let overrides = std::collections::BTreeMap::from([(
        path.to_string(),
        crate::library::TrackMetadataOverride {
            artist: Some("Override Artist".to_string()),
            ..crate::library::TrackMetadataOverride::default()
        },
    )]);
    let dir = MusicScanDir { name_pattern: "{album}/{artist}/{title}".to_string(), ..scan_dir("/pattern") };
    let index = MusicIndex::build_with_deezer_and_overrides(
        &entries,
        &[dir],
        ARTICLES,
        &crate::library::DeezerArtwork::default(),
        &overrides,
    );
    assert_eq!(index.tracks().len(), 1);
    assert_eq!(index.tracks()[0].album_artist_ids.len(), 1);
    assert_eq!(
        index.artists()[index.tracks()[0].album_artist_ids[0]].name.as_ref(),
        "Override Artist",
        "an artist override follows the pattern-derived album artist"
    );
}

#[test]
fn unknown_artist_never_receives_deezer_artist_cover() {
    use crate::library::UNKNOWN_ARTIST;
    let entries = vec![rule_c_track("/lib/Mix/Song.mp3", "Song", "Mix")];
    let deezer = crate::library::DeezerArtwork {
        artists: std::collections::HashMap::from([(
            crate::library::artist_cache_key(UNKNOWN_ARTIST),
            "bogus.jpg".to_string(),
        )]),
        ..Default::default()
    };
    let index = MusicIndex::build_with_deezer(&entries, &[scan_dir("/lib")], ARTICLES, &deezer);
    let unknown = artist_named(&index, UNKNOWN_ARTIST);
    assert_eq!(unknown.cover, None);
}

#[test]
fn view_search_texts_share_the_index_texts_of_fully_visible_entries() {
    let entries =
        vec![track("/lib/a/01.mp3", "One", "Artist A", "Alpha"), track("/lib/b/01.mp3", "Two", "Artist B", "Beta")];
    let index = build(&entries, &[scan_dir("/lib")]);
    let mut albums: Vec<Option<super::MusicAlbum>> = index.albums().iter().cloned().map(Some).collect();
    let visible = super::PositionSet::from([0, 1]);

    let texts = super::view_track_search_texts(&index, &albums, &visible);
    assert!(texts.iter().zip(&index.track_search).all(|(view, global)| Arc::ptr_eq(view, global)));
    let texts = super::view_album_search_texts(&index, &albums);
    assert!(texts.iter().zip(&index.album_search).all(|(view, global)| Arc::ptr_eq(view, global)));

    let renamed = index.tracks()[0].album_id;
    if let Some(album) = &mut albums[renamed] {
        album.name = Arc::from("Gamma");
    }
    let texts = super::view_track_search_texts(&index, &albums, &super::PositionSet::from([0]));
    assert!(texts[0].contains("gamma"));
    assert_eq!(texts[1].as_ref(), "");
}
