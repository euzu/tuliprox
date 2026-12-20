use super::*;
use shared::model::{
    MusicAlbumDto, MusicArtistDto, MusicGenreDto, MusicPlaylistOp, MusicPlaylistOpsRequestDto, MusicQueueOp,
};

fn track(id: &str) -> MusicTrackDto {
    MusicTrackDto {
        id: id.to_string(),
        title: format!("Title {id}"),
        artist: Some("Artist".to_string()),
        album: Some("Album".to_string()),
        album_id: Some("al-1".to_string()),
        artist_id: Some("ar-1".to_string()),
        duration_secs: Some(180),
        track_no: Some(1),
        disc_no: Some(1),
        year: Some(2001),
        genre: Some("Rock".to_string()),
        starred: false,
        rating: 0,
        play_count: 0,
        cover_id: Some("al-1".to_string()),
        suffix: Some("mp3".to_string()),
        content_type: Some("audio/mpeg".to_string()),
        bitrate: Some(320),
        cover_url: None,
    }
}

fn track_with(id: &str, disc_no: Option<u32>, cover_url: Option<&str>, duration_secs: Option<u64>) -> MusicTrackDto {
    let mut dto = track(id);
    dto.disc_no = disc_no;
    dto.cover_url = cover_url.map(str::to_string);
    dto.duration_secs = duration_secs;
    dto
}

fn album(id: &str) -> MusicAlbumDto {
    MusicAlbumDto {
        id: id.to_string(),
        name: format!("Album {id}"),
        artist: Some("Artist".to_string()),
        artist_id: Some("ar-1".to_string()),
        cover_id: Some(id.to_string()),
        song_count: 1,
        duration_secs: 180,
        year: Some(2001),
        genre: Some("Rock".to_string()),
        created_ms: 0,
        compilation: false,
        starred: false,
        rating: 0,
        play_count: 0,
        cover_url: None,
    }
}

fn home_with(
    quick_picks: Vec<MusicTrackDto>,
    listen_again: Vec<MusicAlbumDto>,
    recently_added: Vec<MusicAlbumDto>,
    genres: Vec<MusicGenreDto>,
) -> MusicHomeDto {
    MusicHomeDto { quick_picks, listen_again, forgotten_favourites: Vec::new(), recently_added, genres }
}

#[test]
fn route_stack_opens_details_backs_and_jumps() {
    let mut stack = RouteStack::new(MusicSection::Home);
    assert_eq!(stack.current(), &MusicRoute::Section(MusicSection::Home));
    assert_eq!(stack.depth(), 1);
    assert!(!stack.back(), "the section root has nowhere to go back to");
    assert_eq!(stack.depth(), 1);

    stack.open(RouteEntry::detail(MusicRoute::Album("al-1".to_string()), "Album al-1".to_string()));
    stack.open(RouteEntry::detail(MusicRoute::Artist("ar-1".to_string()), "Artist".to_string()));
    assert_eq!(stack.depth(), 3);
    assert_eq!(stack.current(), &MusicRoute::Artist("ar-1".to_string()));
    assert_eq!(stack.current().section(), MusicSection::Artists);

    stack.open(RouteEntry::detail(MusicRoute::Artist("ar-1".to_string()), "Artist".to_string()));
    assert_eq!(stack.depth(), 3, "opening the current route again stays");

    assert!(stack.back());
    assert_eq!(stack.current(), &MusicRoute::Album("al-1".to_string()));

    stack.open(RouteEntry::detail(MusicRoute::Playlist("pl-1".to_string()), "Mix".to_string()));
    stack.jump_to(0);
    assert_eq!(stack.depth(), 1);
    assert_eq!(stack.current(), &MusicRoute::Section(MusicSection::Home));

    stack.jump_to(9);
    assert_eq!(stack.depth(), 1, "an out-of-range jump keeps the stack");

    stack.go_section(MusicSection::Songs);
    assert_eq!(stack.current(), &MusicRoute::Section(MusicSection::Songs));
    assert_eq!(stack.entries().len(), 1);
}

#[test]
fn section_ids_and_label_keys_cover_every_section_once() {
    let ids: Vec<&str> = MusicSection::ALL.iter().map(|section| section.id()).collect();
    assert_eq!(ids, ["home", "search", "albums", "artists", "songs", "genres", "playlists", "radio"]);
    for section in MusicSection::ALL {
        assert!(section.label_key().starts_with("LABEL."), "{}", section.id());
    }
    assert_eq!(MusicRoute::Album("al-1".to_string()).section(), MusicSection::Albums);
    assert_eq!(MusicRoute::Genre("Rock".to_string()).section(), MusicSection::Genres);
    assert!(!MusicRoute::Section(MusicSection::Home).is_detail());
    assert!(MusicRoute::Playlist("pl-1".to_string()).is_detail());
}

#[test]
fn album_sort_labels_match_the_server_values() {
    assert_eq!(album_sort_label_key("name"), Some("LABEL.MUSIC_BROWSE_SORT_NAME"));
    assert_eq!(album_sort_label_key("frequent"), Some("LABEL.MUSIC_BROWSE_SORT_FREQUENT"));
    assert_eq!(album_sort_label_key("random"), Some("LABEL.MUSIC_BROWSE_SORT_RANDOM"));
    assert_eq!(album_sort_label_key("bogus"), None);
    assert_eq!(ALBUM_SORTS.len(), 6);
}

#[test]
fn duration_formatting_covers_zero_minutes_and_hours() {
    assert_eq!(format_duration_secs(None), "");
    assert_eq!(format_duration_secs(Some(0)), "0:00");
    assert_eq!(format_duration_secs(Some(59)), "0:59");
    assert_eq!(format_duration_secs(Some(60)), "1:00");
    assert_eq!(format_duration_secs(Some(600)), "10:00");
    assert_eq!(format_duration_secs(Some(3599)), "59:59");
    assert_eq!(format_duration_secs(Some(3600)), "1:00:00");
    assert_eq!(format_duration_secs(Some(3661)), "1:01:01");
    assert_eq!(format_duration_secs(Some(36_000)), "10:00:00");

    let tracks = vec![track_with("tr-1", None, None, Some(90)), track_with("tr-2", None, None, None)];
    assert_eq!(total_duration_secs(&tracks), 90);
    assert_eq!(total_duration_secs(&[]), 0);
}

#[test]
fn track_subtitle_drops_missing_parts() {
    let mut dto = track("tr-1");
    assert_eq!(track_subtitle(&dto), "Artist - Album");
    dto.album = None;
    assert_eq!(track_subtitle(&dto), "Artist");
    dto.artist = None;
    dto.album = Some("Album".to_string());
    assert_eq!(track_subtitle(&dto), "Album");
    dto.album = None;
    assert_eq!(track_subtitle(&dto), "");
}

#[test]
fn disc_grouping_keeps_first_seen_order_and_track_order() {
    let tracks = vec![
        track_with("tr-1", Some(1), None, None),
        track_with("tr-2", Some(1), None, None),
        track_with("tr-3", Some(2), None, None),
        track_with("tr-4", Some(1), None, None),
        track_with("tr-5", None, None, None),
    ];
    let groups = group_tracks_by_disc(&tracks);
    assert_eq!(groups.len(), 3);
    assert_eq!(groups[0].disc_no, Some(1));
    let disc_one: Vec<&str> = groups[0].tracks.iter().map(|track| track.id.as_str()).collect();
    assert_eq!(disc_one, ["tr-1", "tr-2", "tr-4"]);
    assert_eq!(groups[1].disc_no, Some(2));
    assert_eq!(groups[2].disc_no, None);
    assert!(spans_multiple_discs(&tracks));

    let single_disc = vec![track_with("tr-1", Some(1), None, None)];
    assert!(!spans_multiple_discs(&single_disc));
    assert!(!spans_multiple_discs(&[]));
    assert_eq!(group_tracks_by_disc(&[]).len(), 0);
}

#[test]
fn mosaic_picks_the_first_distinct_covers_up_to_the_maximum() {
    let tracks = vec![
        track_with("tr-1", None, Some("c1"), None),
        track_with("tr-2", None, None, None),
        track_with("tr-3", None, Some("c1"), None),
        track_with("tr-4", None, Some("c2"), None),
        track_with("tr-5", None, Some("c3"), None),
        track_with("tr-6", None, Some("c4"), None),
        track_with("tr-7", None, Some("c5"), None),
    ];
    assert_eq!(mosaic_cover_urls(&tracks, 4), ["c1", "c2", "c3", "c4"]);
    assert_eq!(mosaic_cover_urls(&tracks, 0).len(), 0);
    assert_eq!(mosaic_cover_urls(&[], 4).len(), 0);
    assert_eq!(mosaic_cover_urls(&tracks[1..2], 4).len(), 0, "a track without a cover contributes none");
    let two = vec![track_with("tr-1", None, Some("c1"), None), track_with("tr-2", None, Some(""), None)];
    assert_eq!(mosaic_cover_urls(&two, 4), ["c1"], "an empty cover url counts as no cover");
}

#[test]
fn page_window_advances_by_received_items_without_gaps() {
    let mut window = PageWindow::new();
    assert_eq!(window.next_offset(), 0);
    assert!(window.has_more(), "before the first page more may exist");
    assert!(window.can_load(false));
    assert!(!window.can_load(true), "a load in flight blocks the next page");

    assert!(window.append(LIBRARY_PAGE_LIMIT, 230));
    assert_eq!(window.next_offset(), 100);
    assert_eq!(window.loaded(), 100);
    assert!(window.append(LIBRARY_PAGE_LIMIT, 230));
    assert_eq!(window.next_offset(), 200);
    assert!(!window.append(30, 230), "the last page ends the list");
    assert_eq!(window.next_offset(), 230);
    assert!(!window.has_more());
    assert!(!window.can_load(false));

    window.reset();
    assert_eq!(window.next_offset(), 0);
    assert!(window.has_more());
}

#[test]
fn page_window_short_and_empty_pages_never_skip_or_loop() {
    let mut window = PageWindow::new();
    assert!(window.append(40, 90), "a short page continues at the received count");
    assert_eq!(window.next_offset(), 40);
    assert!(!window.append(50, 90), "reaching the reported total ends the list");
    assert_eq!(window.next_offset(), 90);
    assert!(!window.has_more());

    let mut empty = PageWindow::new();
    assert!(!empty.append(0, 500), "an empty page ends the list even when the total claims more");
    assert_eq!(empty.next_offset(), 0);
    assert!(!empty.can_load(false));

    let mut exact = PageWindow::new();
    assert!(!exact.append(100, 100), "one exact page fills the total");
}

#[test]
fn page_count_and_offset_are_exact() {
    assert_eq!(page_count(0, 50), 0);
    assert_eq!(page_count(1, 50), 1);
    assert_eq!(page_count(50, 50), 1);
    assert_eq!(page_count(51, 50), 2);
    assert_eq!(page_count(230, 100), 3);
    assert_eq!(page_count(10, 0), 0);
    assert_eq!(page_offset(1, 50), 0);
    assert_eq!(page_offset(2, 50), 50);
    assert_eq!(page_offset(3, 100), 200);
    assert_eq!(page_offset(0, 50), 0);
}

#[test]
fn search_guard_only_accepts_the_latest_generation() {
    let mut guard = SearchGuard::new();
    assert!(!guard.is_current(0));
    let first = guard.begin();
    assert_eq!(first, 1);
    assert!(guard.is_current(first));
    let second = guard.begin();
    assert_eq!(second, 2);
    assert!(!guard.is_current(first), "the stale first answer must drop");
    assert!(guard.is_current(second));
    guard.invalidate();
    assert!(!guard.is_current(second), "invalidation drops the in-flight answer");
    assert!(!guard.is_current(0));
}

#[test]
fn star_overrides_toggle_confirm_and_rollback() {
    let mut stars = StarOverrides::new();
    assert!(stars.is_empty());
    assert!(!stars.effective("tr-1", false));
    stars.set("tr-1", !stars.effective("tr-1", false));
    assert!(stars.effective("tr-1", false), "the optimistic toggle flips at once");
    assert!(!stars.is_empty());

    stars.restore("tr-1");
    assert!(!stars.effective("tr-1", false), "rollback returns to the server value");

    stars.set("tr-1", true);
    stars.confirm("tr-1", true);
    assert!(stars.effective("tr-1", false), "a confirmed toggle stays visible over the stale server value");
    stars.set("tr-1", !stars.effective("tr-1", false));
    assert!(!stars.effective("tr-1", false), "the next toggle unstars the confirmed value");
    stars.confirm("tr-1", false);
    assert!(!stars.effective("tr-1", false));
    stars.set("tr-1", !stars.effective("tr-1", false));
    assert!(stars.effective("tr-1", false), "toggling the confirmed unstarred value stars again");
    stars.restore("tr-1");
    assert!(!stars.effective("tr-1", false), "rollback returns to the confirmed value");

    let mut starred_item = StarOverrides::new();
    starred_item.set("tr-1", !starred_item.effective("tr-1", true));
    assert!(!starred_item.effective("tr-1", true), "toggling a starred item unstars it optimistically");
    stars.set("tr-2", true);
    assert!(stars.effective("tr-2", false));
    assert!(!stars.effective("tr-3", false), "other items keep their server value");
}

#[test]
fn shuffled_tracks_keep_every_track_once_and_are_seed_stable() {
    let tracks: Vec<MusicTrackDto> = (0..8).map(|index| track(&format!("tr-{index}"))).collect();
    let first = shuffled_tracks(&tracks, 42);
    let second = shuffled_tracks(&tracks, 42);
    assert_eq!(first, second, "the same seed gives the same order");
    let mut ids: Vec<&str> = first.iter().map(|track| track.id.as_str()).collect();
    ids.sort_unstable();
    let expected: Vec<String> = (0..8).map(|index| format!("tr-{index}")).collect();
    let expected_refs: Vec<&str> = expected.iter().map(String::as_str).collect();
    assert_eq!(ids, expected_refs, "every track stays exactly once");

    assert_eq!(shuffled_tracks(&[], 7).len(), 0);
    let single = vec![track("tr-1")];
    assert_eq!(shuffled_tracks(&single, 0), single);
    assert_eq!(shuffled_tracks(&tracks, 0), shuffled_tracks(&tracks, 0x9E37_79B9_7F4A_7C15));
}

#[test]
fn home_emptiness_distinguishes_no_music_from_no_history() {
    let empty = home_with(vec![], vec![], vec![], vec![]);
    assert!(!home_has_music(&empty));
    assert!(!home_has_history(&empty));

    let added_only = home_with(vec![], vec![], vec![album("al-1")], vec![]);
    assert!(home_has_music(&added_only));
    assert!(!home_has_history(&added_only));

    let with_history = home_with(vec![track("tr-1")], vec![], vec![], vec![]);
    assert!(home_has_music(&with_history));
    assert!(home_has_history(&with_history));

    let genre_only = home_with(
        vec![],
        vec![],
        vec![],
        vec![MusicGenreDto { name: "Rock".to_string(), song_count: 3, album_count: 1 }],
    );
    assert!(home_has_music(&genre_only));
    assert!(!home_has_history(&genre_only));

    let artist = MusicArtistDto {
        id: "ar-1".to_string(),
        name: "Artist".to_string(),
        cover_id: None,
        album_count: 1,
        starred: false,
        rating: 0,
        cover_url: None,
    };
    assert_eq!(artist.name, "Artist");
}

#[test]
fn history_bookkeeper_restores_the_destination_on_back_and_forward() {
    let mut bookkeeper = HistoryBookkeeper::new();
    let section = RouteEntry::section(MusicSection::Albums);
    let album = RouteEntry::detail(MusicRoute::Album("al-1".to_string()), "Album".to_string());
    let artist = RouteEntry::detail(MusicRoute::Artist("ar-1".to_string()), "Artist".to_string());
    let album_stack = vec![section.clone(), album.clone()];
    let artist_stack = vec![section.clone(), album.clone(), artist];
    let root_stack = vec![section.clone()];

    assert_eq!(bookkeeper.pushed(), 0);
    assert_eq!(bookkeeper.internal_back(), BackAction::RouteStack);
    assert_eq!(bookkeeper.on_popstate(None, &root_stack), None, "no entry waits, the stack stays");
    assert_eq!(bookkeeper.on_popstate(Some(9), &root_stack), None, "an unknown entry restores nothing");

    assert_eq!(bookkeeper.on_detail_opened(1, 2, &album_stack), Some(1), "the first detail page pushes");
    assert_eq!(bookkeeper.pushed(), 1);
    assert_eq!(bookkeeper.on_detail_opened(2, 2, &album_stack), None, "reopening the current route pushes nothing");
    assert_eq!(bookkeeper.pushed(), 1);
    assert_eq!(bookkeeper.on_detail_opened(2, 3, &artist_stack), Some(2), "a stacked detail page pushes again");
    assert_eq!(bookkeeper.pushed(), 2);
    assert_eq!(bookkeeper.internal_back(), BackAction::BrowserHistory);

    assert_eq!(
        bookkeeper.on_popstate(Some(1), &artist_stack),
        Some(album_stack.clone()),
        "browser back restores the album entry"
    );
    assert_eq!(bookkeeper.pushed(), 1);
    assert_eq!(
        bookkeeper.on_popstate(Some(2), &album_stack),
        Some(artist_stack.clone()),
        "browser forward restores the artist entry again"
    );
    assert_eq!(bookkeeper.pushed(), 2);
    assert_eq!(
        bookkeeper.on_popstate(None, &artist_stack),
        Some(root_stack.clone()),
        "back past the first detail restores the section root"
    );
    assert_eq!(bookkeeper.pushed(), 0);
    assert_eq!(bookkeeper.internal_back(), BackAction::RouteStack);
    assert_eq!(bookkeeper.on_popstate(None, &root_stack), None, "further arrivals restore nothing");

    assert_eq!(bookkeeper.on_detail_opened(1, 2, &album_stack), Some(3));
    bookkeeper.reset(&root_stack);
    assert_eq!(bookkeeper.pushed(), 0, "a section change forgets the pushed entries");
    assert_eq!(bookkeeper.on_popstate(Some(3), &root_stack), None, "a forgotten entry restores nothing");
    assert_eq!(bookkeeper.on_popstate(None, &root_stack), None);
}

#[test]
fn history_snapshots_stay_linear_over_600_alternating_opens() {
    let mut stack = RouteStack::new(MusicSection::Albums);
    let mut bookkeeper = HistoryBookkeeper::new();
    for index in 0..600 {
        let entry = if index % 2 == 0 {
            RouteEntry::detail(MusicRoute::Album("al-1".to_string()), "Album".to_string())
        } else {
            RouteEntry::detail(MusicRoute::Artist("ar-1".to_string()), "Artist".to_string())
        };
        let before = stack.depth();
        stack.open(entry);
        bookkeeper.on_detail_opened(before, stack.depth(), stack.entries());
    }
    assert_eq!(bookkeeper.stored_route_count(), 601, "600 opens store one root entry plus one entry per open");
    assert_eq!(bookkeeper.pushed(), 600);
}

#[test]
fn history_reset_root_arrives_under_its_fresh_id_and_clears_pushed() {
    let mut bookkeeper = HistoryBookkeeper::new();
    let section = RouteEntry::section(MusicSection::Artists);
    let album = RouteEntry::detail(MusicRoute::Album("al-1".to_string()), "Album".to_string());
    let artist = RouteEntry::detail(MusicRoute::Artist("ar-1".to_string()), "Artist".to_string());
    let album_stack = vec![section.clone(), album];
    let artist_stack = vec![section.clone(), artist];
    let root_stack = vec![section];

    assert_eq!(bookkeeper.on_detail_opened(1, 2, &album_stack), Some(1));
    let root_id = bookkeeper.reset(&root_stack);
    assert_eq!(root_id, 2, "a reset allocates a fresh root id from the shared counter");
    assert_eq!(
        bookkeeper.on_popstate(Some(root_id), &root_stack),
        Some(root_stack.clone()),
        "the reset root restores on an arrival at its id"
    );
    assert_eq!(bookkeeper.pushed(), 0, "a root arrival clears every pushed entry");
    assert_eq!(bookkeeper.on_detail_opened(1, 2, &artist_stack), Some(3));
    assert_eq!(
        bookkeeper.on_popstate(Some(root_id), &artist_stack),
        Some(root_stack.clone()),
        "back from the new detail restores the reset root"
    );
    assert_eq!(bookkeeper.pushed(), 0);
    assert_eq!(bookkeeper.on_popstate(Some(3), &root_stack), Some(artist_stack.clone()), "forward restores the detail");
    assert_eq!(bookkeeper.pushed(), 1);
    assert_eq!(artist_stack.len(), 2);
}

#[test]
fn history_retired_root_ids_restore_nothing() {
    // Album A, switch to Artists, open Artist B, switch to Genres,
    // open Genre C: a two entry Back lands on the retired Artists
    // root entry, which must not clear the active branch.
    let mut bookkeeper = HistoryBookkeeper::new();
    let albums = RouteEntry::section(MusicSection::Albums);
    let artists = RouteEntry::section(MusicSection::Artists);
    let genres = RouteEntry::section(MusicSection::Genres);
    let album = RouteEntry::detail(MusicRoute::Album("al-a".to_string()), "A".to_string());
    let artist = RouteEntry::detail(MusicRoute::Artist("ar-b".to_string()), "B".to_string());
    let genre = RouteEntry::detail(MusicRoute::Genre("Jazz".to_string()), "C".to_string());

    assert_eq!(bookkeeper.on_detail_opened(1, 2, &[albums, album]), Some(1));
    let artists_root = bookkeeper.reset(std::slice::from_ref(&artists));
    assert_eq!(bookkeeper.on_detail_opened(1, 2, &[artists.clone(), artist]), Some(3));
    let genres_root = bookkeeper.reset(std::slice::from_ref(&genres));
    assert_ne!(artists_root, genres_root, "every reset gets its own root id");
    let genre_stack = vec![genres.clone(), genre];
    assert_eq!(bookkeeper.on_detail_opened(1, 2, &genre_stack), Some(5));

    assert_eq!(bookkeeper.on_popstate(Some(artists_root), &genre_stack), None, "a retired root id restores nothing");
    assert_eq!(bookkeeper.pushed(), 1, "the active branch stays");
    assert_eq!(bookkeeper.on_popstate(Some(genres_root), &genre_stack), Some(vec![genres]));
}

#[test]
fn history_stack_only_back_rebases_the_root_on_the_live_prefix() {
    // Breadcrumb jump to [Albums, A], in-app Back to [Albums],
    // reopen A: Back shows Albums and Forward shows [Albums, A].
    let mut bookkeeper = HistoryBookkeeper::new();
    let albums = RouteEntry::section(MusicSection::Albums);
    let album = RouteEntry::detail(MusicRoute::Album("al-a".to_string()), "A".to_string());
    let album_stack = vec![albums.clone(), album];

    let jump_root = bookkeeper.reset(&album_stack);
    assert_eq!(bookkeeper.internal_back(), BackAction::RouteStack);
    let back_root = bookkeeper.rebase(std::slice::from_ref(&albums));
    assert_ne!(jump_root, back_root);
    let reopened = bookkeeper.on_detail_opened(1, 2, &album_stack);
    assert_eq!(reopened, Some(back_root + 1));
    assert_eq!(
        bookkeeper.on_popstate(Some(back_root), &album_stack),
        Some(vec![albums.clone()]),
        "back restores the live prefix"
    );
    assert_eq!(
        bookkeeper.on_popstate(reopened, &[albums]),
        Some(album_stack.clone()),
        "forward restores the reopened album once"
    );
}

#[test]
fn history_stack_only_back_keeps_forward_details_with_their_prefix() {
    // Breadcrumb jump to [Albums, X], open Y, browser Back to the
    // root entry, in-app Back to [Albums]: browser Forward still
    // restores [Albums, X, Y], until a new detail push drops it.
    let mut bookkeeper = HistoryBookkeeper::new();
    let albums = RouteEntry::section(MusicSection::Albums);
    let artist = RouteEntry::detail(MusicRoute::Artist("ar-x".to_string()), "X".to_string());
    let album = RouteEntry::detail(MusicRoute::Album("al-y".to_string()), "Y".to_string());
    let other = RouteEntry::detail(MusicRoute::Album("al-z".to_string()), "Z".to_string());
    let jump_stack = vec![albums.clone(), artist.clone()];
    let forward_stack = vec![albums.clone(), artist, album];

    let jump_root = bookkeeper.reset(&jump_stack);
    let forward_id = bookkeeper.on_detail_opened(2, 3, &forward_stack).expect("detail push");
    assert_eq!(bookkeeper.on_popstate(Some(jump_root), &forward_stack), Some(jump_stack.clone()));
    assert_eq!(bookkeeper.internal_back(), BackAction::RouteStack);

    let back_root = bookkeeper.rebase(std::slice::from_ref(&albums));
    assert_ne!(back_root, jump_root);
    assert_eq!(
        bookkeeper.on_popstate(Some(forward_id), std::slice::from_ref(&albums)),
        Some(forward_stack.clone()),
        "forward keeps the original prefix of the detail"
    );
    assert_eq!(
        bookkeeper.on_popstate(Some(back_root), &forward_stack),
        Some(vec![albums.clone()]),
        "back from the forward detail lands on the rebased root"
    );

    let other_stack = vec![albums.clone(), other];
    let other_id = bookkeeper.on_detail_opened(1, 2, &other_stack).expect("new push");
    assert_eq!(bookkeeper.on_popstate(Some(forward_id), &other_stack), None, "a new push drops the old branch");
    assert_eq!(bookkeeper.stored_route_count(), 2, "the old base goes with its branch");
    assert_eq!(bookkeeper.on_popstate(Some(other_id), &[albums]), Some(other_stack));
}

#[test]
fn history_first_detail_after_retired_back_is_left_by_one_back() {
    // Album A, Artists (root 2), Artist B, Genres (root 4), browser
    // Back onto the retired root 2, open Genre C. The tab shell
    // restamps the entry below C with the active root, so one Back
    // from C arrives at that root and restores Genres.
    let mut bookkeeper = HistoryBookkeeper::new();
    let albums = RouteEntry::section(MusicSection::Albums);
    let artists = RouteEntry::section(MusicSection::Artists);
    let genres = RouteEntry::section(MusicSection::Genres);
    let album = RouteEntry::detail(MusicRoute::Album("al-a".to_string()), "A".to_string());
    let artist = RouteEntry::detail(MusicRoute::Artist("ar-b".to_string()), "B".to_string());
    let genre = RouteEntry::detail(MusicRoute::Genre("Jazz".to_string()), "C".to_string());

    bookkeeper.on_detail_opened(1, 2, &[albums, album]);
    let artists_root = bookkeeper.reset(std::slice::from_ref(&artists));
    bookkeeper.on_detail_opened(1, 2, &[artists, artist]);
    let genres_root = bookkeeper.reset(std::slice::from_ref(&genres));
    assert_eq!(bookkeeper.on_popstate(Some(artists_root), std::slice::from_ref(&genres)), None);
    assert_eq!(bookkeeper.current_id(), genres_root, "the entry below the next detail gets the active root");

    let genre_stack = vec![genres.clone(), genre];
    let opened = bookkeeper.on_detail_opened(1, 2, &genre_stack).expect("detail push");
    assert_eq!(
        bookkeeper.on_popstate(Some(genres_root), &genre_stack),
        Some(vec![genres]),
        "one Back from the detail restores the active root"
    );
    assert_eq!(bookkeeper.on_popstate(Some(opened), &[]), Some(genre_stack));
}

#[test]
fn history_nested_detail_after_foreign_back_is_left_by_one_back() {
    // Albums, open A (1) and B (2), browser Back onto an entry with
    // an unknown id: nothing restores and B stays pushed. Opening C
    // restamps the entry below with B, so one Back from C restores B.
    let mut bookkeeper = HistoryBookkeeper::new();
    let albums = RouteEntry::section(MusicSection::Albums);
    let a = RouteEntry::detail(MusicRoute::Album("al-a".to_string()), "A".to_string());
    let b = RouteEntry::detail(MusicRoute::Artist("ar-b".to_string()), "B".to_string());
    let c = RouteEntry::detail(MusicRoute::Album("al-c".to_string()), "C".to_string());
    let b_stack = vec![albums.clone(), a.clone(), b];
    bookkeeper.on_detail_opened(1, 2, &[albums.clone(), a]);
    let b_id = bookkeeper.on_detail_opened(2, 3, &b_stack).expect("push b");
    assert_eq!(bookkeeper.on_popstate(Some(999), &b_stack), None, "a foreign entry restores nothing");
    assert_eq!(bookkeeper.current_id(), b_id, "the entry below the next detail gets the active parent");
    let mut c_stack = b_stack.clone();
    c_stack.push(c);
    bookkeeper.on_detail_opened(3, 4, &c_stack).expect("push c");
    assert_eq!(bookkeeper.on_popstate(Some(b_id), &c_stack), Some(b_stack));
}

#[test]
fn history_new_push_after_back_drops_the_forward_branch() {
    let mut bookkeeper = HistoryBookkeeper::new();
    let section = RouteEntry::section(MusicSection::Albums);
    let album = RouteEntry::detail(MusicRoute::Album("al-1".to_string()), "Album".to_string());
    let artist = RouteEntry::detail(MusicRoute::Artist("ar-1".to_string()), "Artist".to_string());
    let playlist = RouteEntry::detail(MusicRoute::Playlist("pl-1".to_string()), "Mix".to_string());
    let album_stack = vec![section.clone(), album.clone()];
    let artist_stack = vec![section.clone(), album.clone(), artist];
    let playlist_stack = vec![section.clone(), album, playlist];

    assert_eq!(bookkeeper.on_detail_opened(1, 2, &album_stack), Some(1));
    assert_eq!(bookkeeper.on_detail_opened(2, 3, &artist_stack), Some(2));
    assert_eq!(bookkeeper.stored_route_count(), 3, "the root plus one entry per pushed detail");
    assert_eq!(bookkeeper.on_popstate(Some(1), &artist_stack), Some(album_stack.clone()));
    assert_eq!(bookkeeper.stored_route_count(), 3, "an ordinary Back keeps the forward entry for Forward");
    assert_eq!(bookkeeper.on_detail_opened(2, 3, &playlist_stack), Some(3));
    assert_eq!(bookkeeper.stored_route_count(), 3, "the new push releases the dropped forward entry");
    assert_eq!(bookkeeper.on_popstate(Some(2), &playlist_stack), None, "the dropped forward entry restores nothing");
    assert_eq!(bookkeeper.on_popstate(Some(3), &album_stack), Some(playlist_stack.clone()));
    assert_eq!(bookkeeper.on_popstate(Some(1), &playlist_stack), Some(album_stack));
    assert_eq!(bookkeeper.pushed(), 1);
}

#[test]
fn shared_rows_versions_advance_once_per_mutation_across_holders() {
    let counter = std::rc::Rc::new(std::cell::Cell::new(0u64));
    let append_holder = counter.clone();
    let removal_holder = counter.clone();
    assert_eq!(bump_rows_version(&append_holder), 1, "the append takes version one");
    assert_eq!(bump_rows_version(&removal_holder), 2, "the removal takes the next version, never a repeat");
    assert_eq!(counter.get(), 2);
    let wrapped = std::cell::Cell::new(u64::MAX);
    assert_eq!(bump_rows_version(&wrapped), 0, "the counter wraps like the version helper");
    assert_eq!(wrapped.get(), 0);
}

#[test]
fn queue_from_offset_takes_the_clicked_song_and_followers_capped() {
    let tracks: Vec<MusicTrackDto> = (0..5).map(|index| track(&format!("tr-{index}"))).collect();
    let queued = queue_from_offset(&tracks, 2);
    assert_eq!(queued.iter().map(|queued| queued.id.as_str()).collect::<Vec<_>>(), ["tr-2", "tr-3", "tr-4"]);
    assert!(queue_from_offset(&tracks, 5).is_empty(), "past the end queues nothing");
    assert_eq!(queue_from_offset(&tracks, 0).len(), 5);

    let many: Vec<MusicTrackDto> = (0..600).map(|index| track(&format!("tr-{index}"))).collect();
    let capped = queue_from_offset(&many, 50);
    assert_eq!(capped.len(), SONGS_QUEUE_CAP, "the queue caps at 500 songs");
    assert_eq!(capped[0].id, "tr-50");
    assert_eq!(capped[SONGS_QUEUE_CAP - 1].id, "tr-549");
}

#[test]
fn generated_cover_hue_is_deterministic_with_exact_values() {
    assert_eq!(generated_cover_hue("al-1"), 42);
    assert_eq!(generated_cover_hue("ar-1"), 276);
    assert_eq!(generated_cover_hue("tr-1"), 41);
    assert_eq!(generated_cover_hue(""), 61);
    assert_eq!(generated_cover("al-abc123", "Some Album").hue, 223);
    assert_eq!(generated_cover_hue("al-1"), generated_cover_hue("al-1"));
}

#[test]
fn generated_cover_initials_cover_word_counts_and_empty_names() {
    assert_eq!(generated_cover_initials("Jazz"), "J");
    assert_eq!(generated_cover_initials("jazz fusion"), "JF");
    assert_eq!(generated_cover_initials("  Jazz   Fusion Night  "), "JF");
    assert_eq!(generated_cover_initials(""), "?");
    assert_eq!(generated_cover_initials("   "), "?");
    assert_eq!(generated_cover("al-1", "Blue Sky").initials, "BS");
}

#[test]
fn loaded_page_key_binds_rows_numbers_and_offsets_to_their_request() {
    let key = LoadedPageKey { page: 2, page_size: 50, sort: "title".to_string() };
    assert!(key.matches(2, 50, "title"));
    assert!(!key.matches(1, 50, "title"), "page one rows never match a page two request");
    assert!(!key.matches(2, 100, "title"));
    assert!(!key.matches(2, 50, "artist"));
    assert_eq!(key.first_number(), 51, "the first row of page two is number 51");
    assert_eq!(key.offset_in_page(50), 0, "the first displayed song sits at page offset 0");
    assert_eq!(key.offset_in_page(57), 7);
    assert_eq!(key.offset_in_page(10), 0, "an offset before the page clamps to the page start");

    let first = LoadedPageKey { page: 1, page_size: 50, sort: "artist".to_string() };
    assert_eq!(first.first_number(), 1);
    assert_eq!(first.offset_in_page(0), 0);
}

fn metadata(
    id: &str,
    artist: Option<&str>,
    album_artist: Option<&str>,
    album: Option<&str>,
    genres: &[&str],
    year: Option<u32>,
) -> MusicTrackMetadataDto {
    MusicTrackMetadataDto {
        id: id.to_string(),
        title: Some(format!("Title {id}")),
        title_source: "tag".to_string(),
        artist: artist.map(str::to_string),
        artist_source: "tag".to_string(),
        album_artist: album_artist.map(str::to_string),
        album_artist_source: "tag".to_string(),
        album: album.map(str::to_string),
        album_source: "tag".to_string(),
        genres: genres.iter().map(std::string::ToString::to_string).collect(),
        genre_source: "tag".to_string(),
        year,
        year_source: "tag".to_string(),
        track: Some(1),
        track_source: "tag".to_string(),
        disc: None,
        disc_source: "derived".to_string(),
        cover_url: None,
        cover_source: None,
        has_custom_cover: false,
    }
}

#[test]
fn bulk_field_states_report_common_values_and_mixed_fields() {
    let items = vec![
        metadata("tr-1", Some("Alpha"), Some("Alpha"), Some("One"), &["Jazz"], Some(2001)),
        metadata("tr-2", Some("Alpha"), Some("Beta"), Some("One"), &["Jazz"], Some(2002)),
        metadata("tr-3", Some("Alpha"), None, Some("Two"), &["Rock"], None),
    ];
    assert_eq!(bulk_artist_state(&items), BulkFieldState::Common(Some("Alpha".to_string())));
    assert_eq!(bulk_album_artist_state(&items), BulkFieldState::Mixed);
    assert_eq!(bulk_album_state(&items), BulkFieldState::Mixed);
    assert_eq!(bulk_genres_state(&items), BulkFieldState::Mixed);
    assert_eq!(bulk_year_state(&items), BulkFieldState::Mixed);
    assert!(bulk_album_artist_state(&items).is_mixed());
    assert_eq!(bulk_album_artist_state(&items).common(), None);

    let same = vec![
        metadata("tr-1", Some("Alpha"), Some("Alpha"), Some("One"), &["Jazz"], Some(2001)),
        metadata("tr-2", Some("Alpha"), Some("Alpha"), Some("One"), &["Jazz"], Some(2001)),
    ];
    assert_eq!(bulk_album_artist_state(&same), BulkFieldState::Common(Some("Alpha".to_string())));
    assert_eq!(bulk_genres_state(&same), BulkFieldState::Common(Some(vec!["Jazz".to_string()])));
    assert_eq!(bulk_year_state(&same), BulkFieldState::Common(Some(2001)));

    let empty: Vec<MusicTrackMetadataDto> = Vec::new();
    assert_eq!(bulk_artist_state(&empty), BulkFieldState::Common(None));
}

#[test]
fn bulk_request_builder_only_sets_edited_fields() {
    let ids = vec!["tr-1".to_string(), "tr-2".to_string()];
    let edits = BulkMetadataEdits {
        artist: Some("New Artist".to_string()),
        album_artist: None,
        album: None,
        genres: Some(Vec::new()),
        year: Some(2010),
        clear_fields: Vec::new(),
        renumber_by_filename: true,
    };
    let request = build_bulk_request(&ids, &edits);
    assert_eq!(request.ids, ids);
    assert_eq!(request.set.artist.as_deref(), Some("New Artist"));
    assert_eq!(request.set.album_artist, None, "untouched mixed field stays out");
    assert_eq!(request.set.album, None, "untouched mixed field stays out");
    assert_eq!(request.set.genres, None, "an emptied genre list clears instead of setting");
    assert_eq!(request.clear, vec!["genre".to_string()]);
    assert_eq!(request.set.year, Some(2010));
    assert!(request.renumber_by_filename);

    let untouched = build_bulk_request(&ids, &BulkMetadataEdits::default());
    assert_eq!(untouched.set, shared::model::MusicBulkMetadataSetDto::default());
    assert_eq!(untouched.clear, Vec::<String>::new());
    assert!(!untouched.renumber_by_filename);
}

#[test]
fn bulk_request_builder_clears_fields_edited_to_empty() {
    let ids = vec!["tr-1".to_string()];
    let edits = BulkMetadataEdits {
        artist: None,
        album_artist: None,
        album: None,
        genres: None,
        year: None,
        clear_fields: vec!["artist".to_string(), "album".to_string(), "year".to_string()],
        renumber_by_filename: false,
    };
    let request = build_bulk_request(&ids, &edits);
    assert_eq!(request.clear, vec!["artist".to_string(), "album".to_string(), "year".to_string()]);
    assert_eq!(request.set.artist, None, "a cleared field sets nothing");
    assert_eq!(request.set.year, None);

    let deduped =
        BulkMetadataEdits { genres: Some(Vec::new()), clear_fields: vec!["genre".to_string()], ..Default::default() };
    assert_eq!(build_bulk_request(&ids, &deduped).clear, vec!["genre".to_string()], "genre clears only once");
}

#[test]
fn star_failure_restores_the_confirmed_value() {
    let mut stars = StarOverrides::new();
    assert_eq!(stars.confirmed_value("tr-1"), None, "no write confirmed a value yet");
    let first_gen = stars.begin_toggle("tr-1", true).unwrap_or(0);
    assert_eq!(first_gen, 1, "the first toggle takes generation one");
    assert!(stars.is_pending("tr-1"), "the star write is in flight");
    assert!(stars.effective("tr-1", false), "the first toggle stars optimistically");
    assert!(stars.confirm_if_current("tr-1", first_gen, true), "the star write confirms");
    assert!(!stars.is_pending("tr-1"), "the confirm settles the in-flight write");
    assert_eq!(stars.confirmed_value("tr-1"), Some(true), "the confirmed star is the rollback target");
    let second_gen = stars.begin_toggle("tr-1", false).unwrap_or(0);
    assert_eq!(second_gen, 2, "the settled toggle frees the next generation");
    assert!(!stars.effective("tr-1", false), "the second toggle unstars optimistically");
    assert!(stars.restore_if_current("tr-1", second_gen), "the failed unstar applies");
    assert!(stars.effective("tr-1", false), "a failed unstar restores the confirmed star");
    assert!(!stars.is_pending("tr-1"), "the rollback settles the in-flight write");

    let mut plain = StarOverrides::new();
    plain.set("tr-1", true);
    plain.restore("tr-1");
    assert!(!plain.effective("tr-1", false), "without a confirmed value the server value shows again");
}

#[test]
fn stale_star_completion_never_overwrites_the_newer_entry() {
    let mut stars = StarOverrides::new();
    let first_gen = stars.next_generation("tr-1");
    assert_eq!(first_gen, 1);
    stars.set("tr-1", !stars.effective("tr-1", false));
    assert!(stars.effective("tr-1", false));
    let second_gen = stars.next_generation("tr-1");
    assert_eq!(second_gen, 2);
    assert!(!stars.is_current_generation("tr-1", first_gen));
    assert!(stars.is_current_generation("tr-1", second_gen));
    stars.set("tr-1", !stars.effective("tr-1", false));
    assert!(!stars.effective("tr-1", false), "the second toggle unstars");

    assert!(stars.confirm_if_current("tr-1", second_gen, false), "the newer completion applies");
    assert!(!stars.confirm_if_current("tr-1", first_gen, true), "the older completion is dropped");
    assert!(!stars.effective("tr-1", false), "the newer unstar stays in place");

    stars.set("tr-2", true);
    let gen_a = stars.next_generation("tr-1");
    assert_eq!(gen_a, 3);
    assert!(!stars.restore_if_current("tr-1", first_gen), "a stale rollback is dropped");
    assert!(!stars.effective("tr-1", false));
    assert!(stars.restore_if_current("tr-1", gen_a), "the current rollback applies");
    assert!(!stars.effective("tr-1", false), "the current entry restores its confirmed value");
    assert!(stars.effective("tr-2", false), "an unrelated entry survives every completion");
}

#[test]
fn reselecting_the_failed_page_retries_instead_of_staying_put() {
    assert_eq!(page_change_action(2, true, 2), PageChangeAction::Retry);
    assert_eq!(page_change_action(2, true, 3), PageChangeAction::Select(3));
    assert_eq!(page_change_action(2, true, 1), PageChangeAction::Select(1));
    assert_eq!(page_change_action(2, false, 2), PageChangeAction::Select(2));
    assert_eq!(page_change_action(1, true, 1), PageChangeAction::Retry);
}

#[test]
fn songs_sort_state_follows_the_server_sort() {
    assert_eq!(song_sort_state("artist", 3, 2), Some((3, SortOrder::Asc)));
    assert_eq!(song_sort_state("title", 3, 2), Some((2, SortOrder::Asc)));
    assert_eq!(song_sort_state("recent", 3, 2), Some((2, SortOrder::Asc)));
}

#[test]
fn overlapping_star_failures_keep_the_server_value() {
    // Mirrors the menus.rs toggle flow: star, then a second click
    // while the star write is still in flight, then both writes
    // fail. Serialization keeps one write per item, and the
    // rollback target stays the confirmed state (none here), so
    // the unconfirmed optimistic star never survives.
    let mut stars = StarOverrides::new();
    let first_gen = stars.begin_toggle("tr-1", true).unwrap_or(0);
    assert_eq!(first_gen, 1, "the first toggle takes generation one");
    assert!(stars.effective("tr-1", false), "the first toggle stars optimistically");
    assert_eq!(stars.begin_toggle("tr-1", false), None, "a second toggle waits while the first write runs");
    assert!(stars.effective("tr-1", false), "the ignored toggle changes nothing");
    assert!(!stars.is_current_generation("tr-1", 2), "the ignored toggle takes no generation");

    assert!(stars.restore_if_current("tr-1", first_gen), "the failed star applies");
    assert!(!stars.effective("tr-1", false), "the failed star leaves the item unstarred");
    assert!(!stars.is_pending("tr-1"), "the failure settles the in-flight write");

    let second_gen = stars.begin_toggle("tr-1", true).unwrap_or(0);
    assert_eq!(second_gen, 2, "the settled failure frees the next toggle");
    assert!(stars.effective("tr-1", false), "the retry stars optimistically again");
    assert!(stars.restore_if_current("tr-1", second_gen), "the second failure applies");
    assert!(!stars.effective("tr-1", false), "both writes failed, so the item stays unstarred");
    assert_eq!(stars.confirmed_value("tr-1"), None, "no failure confirms a value");
}

#[test]
fn failed_unstar_after_a_confirmed_star_stays_starred() {
    let mut stars = StarOverrides::new();
    let first_gen = stars.begin_toggle("tr-1", true).unwrap_or(0);
    assert!(stars.confirm_if_current("tr-1", first_gen, true), "the star confirms");
    let second_gen = stars.begin_toggle("tr-1", false).unwrap_or(0);
    assert_eq!(second_gen, 2, "the confirmed star frees the unstar toggle");
    assert!(!stars.effective("tr-1", false), "the unstar shows at once");
    assert!(stars.restore_if_current("tr-1", second_gen), "the failed unstar applies");
    assert!(stars.effective("tr-1", false), "the confirmed star survives the failed unstar");
}

#[test]
fn fresh_dto_reconciles_stale_confirmed_star_overrides() {
    // A rerender with the same (old) DTO keeps the confirmed
    // overlay: no reconcile runs, so the confirmed star still
    // shows over the stale server value.
    let mut stars = StarOverrides::new();
    let gen = stars.begin_toggle("tr-1", true).unwrap_or(0);
    assert!(stars.confirm_if_current("tr-1", gen, true), "the star write confirms");
    assert!(stars.effective("tr-1", false), "the confirmed star shows over the old DTO");
    assert_eq!(stars.confirmed_value("tr-1"), Some(true));

    // Fresh DTO now reflects the confirmed value: the overlay is
    // dropped and the DTO alone carries the state.
    stars.reconcile_fresh(&[("tr-1".to_string(), true)]);
    assert_eq!(stars.confirmed_value("tr-1"), None, "a confirmed value the DTO now shows is dropped");
    assert!(stars.effective("tr-1", true), "the fresh DTO value shows starred");

    // Fresh DTO disagrees with a stale confirmed value (another
    // client unstarred): the fresh DTO wins and the confirmed
    // value no longer serves as the rollback target.
    let gen = stars.begin_toggle("tr-1", true).unwrap_or(0);
    assert!(stars.confirm_if_current("tr-1", gen, true), "the star confirms again");
    stars.reconcile_fresh(&[("tr-1".to_string(), false)]);
    assert_eq!(stars.confirmed_value("tr-1"), None, "a stale confirmed value is dropped");
    assert!(!stars.effective("tr-1", false), "the fresh unstarred DTO wins");

    // An item absent from the fresh list keeps its overlay.
    let gen = stars.begin_toggle("tr-2", true).unwrap_or(0);
    assert!(stars.confirm_if_current("tr-2", gen, true));
    stars.reconcile_fresh(&[("tr-1".to_string(), false)]);
    assert_eq!(stars.confirmed_value("tr-2"), Some(true), "an absent item keeps its confirmed value");
    assert!(stars.effective("tr-2", false), "an absent item keeps its shown overlay");
}

#[test]
fn fresh_dto_reconcile_keeps_a_write_in_flight() {
    let mut stars = StarOverrides::new();
    let first = stars.begin_toggle("tr-1", true).unwrap_or(0);
    assert!(stars.confirm_if_current("tr-1", first, true), "the star confirms");
    let second = stars.begin_toggle("tr-1", false).unwrap_or(0);
    assert!(stars.is_pending("tr-1"), "the unstar write is in flight");
    assert!(!stars.effective("tr-1", false), "the optimistic unstar shows");

    // A fresh DTO lands while the write runs: the pending entry
    // keeps its optimistic value and its rollback target.
    stars.reconcile_fresh(&[("tr-1".to_string(), true)]);
    assert!(stars.is_pending("tr-1"), "the write stays in flight");
    assert!(!stars.effective("tr-1", false), "the optimistic unstar survives the fresh DTO");
    assert_eq!(stars.confirmed_value("tr-1"), Some(true), "the rollback target survives");

    // Once the write settles, a later failed toggle restores the
    // pre-write confirmed value, not the fresh DTO value alone.
    assert!(stars.restore_if_current("tr-1", second), "the failed unstar applies");
    assert!(stars.effective("tr-1", true), "rollback returns to the confirmed star");
}

#[test]
fn reconcile_keeps_a_write_that_raced_the_fetch_and_accepts_older_writes() {
    // A fetch records the write revision at its start. A write
    // that starts (or settles) after that revision keeps its
    // overlay when the fetch lands, because the fetched DTO can
    // predate it; a write older than the fetch start accepts the
    // server value.
    let mut stars = StarOverrides::new();
    let fetch_revision = stars.write_revision();
    assert_eq!(fetch_revision, 0);
    let gen = stars.begin_toggle("tr-1", true).unwrap_or(0);
    assert!(stars.confirm_if_current("tr-1", gen, true), "the star write confirms during the fetch");
    stars.reconcile_fresh_at(&[("tr-1".to_string(), false)], fetch_revision);
    assert!(stars.effective("tr-1", false), "the racing write keeps its overlay over the stale DTO");
    assert_eq!(stars.confirmed_value("tr-1"), Some(true), "the racing write keeps its rollback target");

    let settled_revision = stars.write_revision();
    assert!(settled_revision > fetch_revision, "the write advanced the revision");
    stars.reconcile_fresh_at(&[("tr-1".to_string(), false)], settled_revision);
    assert!(!stars.effective("tr-1", false), "a write older than the fetch accepts the server value");
    assert_eq!(stars.confirmed_value("tr-1"), None, "the accepted server value drops the overlay");

    // A write that starts before the fetch but settles after the
    // fetch start also keeps its overlay.
    let gen = stars.begin_toggle("tr-1", true).unwrap_or(0);
    let racing_revision = stars.write_revision();
    assert!(stars.confirm_if_current("tr-1", gen, true), "the star settles after the fetch started");
    stars.reconcile_fresh_at(&[("tr-1".to_string(), false)], racing_revision);
    assert!(stars.effective("tr-1", false), "the late settle keeps its overlay");
    assert_eq!(stars.confirmed_value("tr-1"), Some(true));
}

#[test]
fn reconcile_runs_for_every_accepted_response_even_with_equal_values() {
    // The trigger is the accepted response, not a value change:
    // reconciling the same values twice drops the overlay at the
    // first accepted response whose fetch started after the write.
    let mut stars = StarOverrides::new();
    let gen = stars.begin_toggle("tr-1", true).unwrap_or(0);
    assert!(stars.confirm_if_current("tr-1", gen, true), "the star confirms");
    let revision = stars.write_revision();
    stars.reconcile_fresh_at(&[("tr-1".to_string(), true)], revision);
    assert_eq!(stars.confirmed_value("tr-1"), None, "the first accepted response drops the overlay");
    assert!(stars.effective("tr-1", true), "the DTO carries the confirmed value");
    stars.reconcile_fresh_at(&[("tr-1".to_string(), true)], revision);
    assert_eq!(stars.confirmed_value("tr-1"), None, "a second equal response reconciles to the same state");
    assert!(stars.effective("tr-1", true));
}

#[test]
fn reconcile_with_one_page_keeps_retained_items_unreconciled() {
    // Infinite lists reconcile only the items of the page that
    // was fetched; retained items from earlier pages keep their
    // overlays because their DTO rows were not refetched.
    let mut stars = StarOverrides::new();
    let first = stars.begin_toggle("tr-1", true).unwrap_or(0);
    assert!(stars.confirm_if_current("tr-1", first, true), "the page one star confirms");
    let second = stars.begin_toggle("tr-2", true).unwrap_or(0);
    assert!(stars.confirm_if_current("tr-2", second, true), "the page two star confirms");
    let revision = stars.write_revision();
    stars.reconcile_fresh_at(&[("tr-2".to_string(), true)], revision);
    assert_eq!(stars.confirmed_value("tr-2"), None, "the fetched page item reconciles");
    assert_eq!(stars.confirmed_value("tr-1"), Some(true), "the retained item keeps its confirmed value");
    assert!(stars.effective("tr-1", false), "the retained item keeps its shown overlay over its old DTO row");
}

#[test]
fn one_shared_star_map_blocks_and_shows_both_surfaces() {
    // The star column and the Actions menu write to one shared
    // map: a toggle started by one surface blocks the other, and
    // a confirmed star reads as starred on both surfaces.
    let mut stars = StarOverrides::new();
    let gen = stars.begin_toggle("tr-1", true).unwrap_or(0);
    assert_eq!(stars.begin_toggle("tr-1", false), None, "the other surface waits while a write runs");
    assert!(stars.confirm_if_current("tr-1", gen, true), "the first surface confirms");
    assert!(stars.effective("tr-1", false), "the menu surface reads the confirmed star");
    let second = stars.begin_toggle("tr-1", false).unwrap_or(0);
    assert!(stars.restore_if_current("tr-1", second), "the menu surface unstar fails");
    assert!(stars.effective("tr-1", false), "the column surface still reads starred");
}

#[test]
fn first_page_replaces_rows_and_window_instead_of_appending() {
    use std::cell::RefCell;
    let existing = Rc::new(RefCell::new(vec!["old-1".to_string(), "old-2".to_string()]));
    append_page_shared(&existing, vec!["new-1".to_string()], 0);
    assert_eq!(existing.borrow().as_slice(), ["new-1"], "offset zero builds rows from the page alone");
    append_page_shared(&existing, vec!["old-1".to_string(), "old-2".to_string()], 0);
    append_page_shared(&existing, vec!["new-1".to_string()], 2);
    assert_eq!(existing.borrow().as_slice(), ["old-1", "old-2", "new-1"], "later offsets append to the loaded rows");

    let mut window = PageWindow::new();
    assert!(window.append(2, 10));
    let restarted = paged_window(&window, 1, 7, 0);
    assert_eq!(restarted.loaded(), 1, "offset zero restarts the window at the new page");
    assert_eq!(restarted.next_offset(), 1);
    let appended = paged_window(&window, 1, 10, 2);
    assert_eq!(appended.loaded(), 3, "later offsets keep counting loaded items");
    assert_eq!(appended.next_offset(), 3);
}

#[test]
fn live_star_owner_settles_past_a_stale_render_snapshot() {
    let cell = StarOwnerCell::new();
    let render_snapshot = cell.snapshot();
    let generation = std::cell::Cell::new(0_u64);
    cell.apply(&|current| match current.begin_toggle("tr-1", true) {
        Some(gen) => {
            generation.set(gen);
            true
        }
        None => false,
    });
    let generation = generation.get();
    assert!(generation != 0, "the toggle applies synchronously");
    assert_eq!(render_snapshot.write_revision(), 0, "the render snapshot stays stale");
    let fetch_revision = cell.write_revision();
    assert!(fetch_revision != 0, "the fetch start reads the live revision");
    assert!(cell.apply(&|current| current.confirm_if_current("tr-1", generation, true)), "the settle applies");
    cell.apply(&|current| {
        current.reconcile_fresh_at(&[("tr-1".to_string(), false)], fetch_revision);
        true
    });
    let settled = cell.snapshot();
    assert!(!settled.is_pending("tr-1"), "the settled item is no longer pending");
    assert!(settled.effective("tr-1", false), "the settled value survives the stale fetch answer");
    let second = std::cell::Cell::new(0_u64);
    cell.apply(&|current| match current.begin_toggle("tr-1", false) {
        Some(gen) => {
            second.set(gen);
            true
        }
        None => false,
    });
    let second = second.get();
    assert!(second != 0 && second != generation, "the item toggles again after the settle");
}

#[test]
fn source_builders_carry_exactly_the_chosen_fields() {
    assert_eq!(shuffle_seed_for(true, 42), Some(42));
    assert_eq!(shuffle_seed_for(false, 42), None);
    let ordered = queue_source("album", "al-1", None, shuffle_seed_for(false, 42));
    assert_eq!(
        serde_json::to_string(&ordered).expect("ordered source serializes"),
        "{\"source\":\"album\",\"id\":\"al-1\"}"
    );
    let shuffled = queue_source("playlist", "pl-1", Some(2), shuffle_seed_for(true, 7));
    assert_eq!(
        shuffled,
        MusicQueueSourceDto {
            source: "playlist".to_string(),
            id: "pl-1".to_string(),
            start_index: Some(2),
            shuffle_seed: Some(7),
        }
    );
    assert_eq!(
        serde_json::to_string(&MusicQueueOp::PlaySource { source: shuffled }).expect("play source serializes"),
        "{\"op\":\"play_source\",\"source\":{\"source\":\"playlist\",\"id\":\"pl-1\",\"start_index\":2,\"shuffle_seed\":7}}"
    );
    let append = playlist_source("artist", "ar-1");
    assert_eq!(
        serde_json::to_string(&MusicPlaylistOp::AppendSource { source: append }).expect("append source serializes"),
        "{\"op\":\"append_source\",\"source\":{\"source\":\"artist\",\"id\":\"ar-1\"}}"
    );
    let batch = MusicPlaylistOpsRequestDto {
        revision: None,
        view_revision: None,
        ops: vec![MusicPlaylistOp::RemoveAt { positions: vec![3] }],
    };
    assert_eq!(
        serde_json::to_string(&batch).expect("playlist ops serialize"),
        "{\"ops\":[{\"op\":\"remove_at\",\"positions\":[3]}]}"
    );
}

#[test]
fn playlist_pages_restart_when_the_revision_moves_under_loaded_rows() {
    assert_eq!(playlist_page_action(None, 7, 42, 0), PlaylistPageAction::Replace);
    assert_eq!(playlist_page_action(Some((7, 42)), 9, 42, 0), PlaylistPageAction::Replace);
    assert_eq!(playlist_page_action(Some((7, 42)), 7, 42, 100), PlaylistPageAction::Append);
    assert_eq!(
        playlist_page_action(Some((7, 42)), 9, 42, 100),
        PlaylistPageAction::Restart,
        "a later page of a newer revision never joins rows of the old one"
    );
    assert_eq!(
        playlist_page_action(Some((7, 42)), 7, 43, 100),
        PlaylistPageAction::Restart,
        "a catalog view change restarts paging even at the same playlist revision"
    );
    assert_eq!(
        playlist_page_action(None, 9, 42, 100),
        PlaylistPageAction::Restart,
        "a later page without held rows restarts at offset zero"
    );
}

#[test]
fn ordinary_paging_blocks_only_while_a_prefix_reload_awaits_retry() {
    assert!(playlist_paging_blocked(true, Some(37)), "a failed prefix reload blocks paging");
    assert!(playlist_paging_blocked(true, Some(0)), "a zero target still blocks paging");
    assert!(!playlist_paging_blocked(true, None), "a plain failed page does not block paging");
    assert!(!playlist_paging_blocked(false, Some(37)), "a running reload blocks through its loading state");
    assert!(!playlist_paging_blocked(false, None));
}

#[test]
fn playlist_page_retry_reruns_the_failed_prefix_reload_with_its_count() {
    assert_eq!(playlist_retry_action(Some(37)), PlaylistRetry::ReloadPrefix(37));
    assert_eq!(playlist_retry_action(Some(0)), PlaylistRetry::ReloadPrefix(0));
    assert_eq!(playlist_retry_action(None), PlaylistRetry::LoadNextPage);
}

#[test]
fn refreshed_playlist_list_gives_the_retry_the_new_revision() {
    fn playlist(id: &str, revision: u64) -> shared::model::MusicPlaylistDto {
        shared::model::MusicPlaylistDto {
            id: id.to_string(),
            name: id.to_string(),
            comment: None,
            owner: "alice".to_string(),
            public: false,
            song_count: 0,
            duration_secs: 0,
            created_ms: 0,
            changed_ms: 0,
            cover_url: None,
            source_url: None,
            revision,
            view_revision: 0,
        }
    }
    let stale = vec![playlist("pl-1", 3)];
    assert_eq!(playlist_revision_in(&stale, "pl-1"), Some(3));
    let refreshed = vec![playlist("pl-1", 9), playlist("pl-2", 1)];
    assert_eq!(playlist_revision_in(&refreshed, "pl-1"), Some(9), "the retry binds to the refreshed revision");
    assert_eq!(playlist_revision_in(&refreshed, "pl-missing"), None);
}

#[test]
fn append_page_shared_appends_in_place_for_every_holder() {
    use std::cell::RefCell;
    let mut initial = Vec::with_capacity(8);
    initial.push("a".to_string());
    initial.push("b".to_string());
    let held = Rc::new(RefCell::new(initial));
    let mirror = held.clone();
    let buffer = held.borrow().as_ptr();
    append_page_shared(&held, vec!["c".to_string()], 2);
    assert_eq!(mirror.borrow().as_slice(), ["a", "b", "c"], "a second holder sees the appended page");
    assert_eq!(held.borrow().as_ptr(), buffer, "appending reuses the same buffer");
    append_page_shared(&held, vec!["z".to_string()], 0);
    assert_eq!(mirror.borrow().as_slice(), ["z"], "offset zero replaces the shared rows");
}

#[test]
fn a_playlist_edit_applies_only_while_the_live_revision_is_the_submitted_one() {
    assert!(playlist_edit_still_current(Some(7), 7), "unchanged revision applies");
    assert!(!playlist_edit_still_current(Some(8), 7), "a newer live revision means a page or edit landed meanwhile");
    assert!(!playlist_edit_still_current(None, 7), "a missing live detail never applies");
}

#[test]
fn a_header_keeps_loaded_rows_only_when_the_view_revision_matches() {
    assert!(playlist_header_keeps_rows(42, 42), "the same catalog view keeps the rows");
    assert!(!playlist_header_keeps_rows(42, 43), "a newer catalog view shifts visible positions");
    assert!(!playlist_header_keeps_rows(43, 42), "an older catalog view does not keep the rows either");
}

#[test]
fn a_delayed_header_never_replaces_a_newer_held_header() {
    assert!(playlist_header_applies(7, 8), "a newer answer applies");
    assert!(playlist_header_applies(7, 7), "a same-revision answer applies");
    assert!(!playlist_header_applies(9, 7), "an older answer is ignored");
}

#[test]
fn a_list_page_restarts_when_the_total_changes_between_pages() {
    assert_eq!(
        playlist_list_page_action(Some(101), 101, 100, 100),
        PlaylistListPageAction::Append,
        "a steady total appends"
    );
    assert_eq!(
        playlist_list_page_action(Some(101), 100, 100, 100),
        PlaylistListPageAction::Restart,
        "a shrunk total restarts from zero"
    );
    assert_eq!(
        playlist_list_page_action(Some(101), 102, 1, 100),
        PlaylistListPageAction::Restart,
        "a grown total restarts from zero"
    );
    assert_eq!(
        playlist_list_page_action(Some(101), 101, 0, 100),
        PlaylistListPageAction::Restart,
        "an empty later page means the list shifted under the offset"
    );
    assert_eq!(
        playlist_list_page_action(None, 5, 5, 0),
        PlaylistListPageAction::Append,
        "the first page always establishes the list"
    );
    assert!(!page_restarts_exhausted(0));
    assert!(!page_restarts_exhausted(1));
    assert!(page_restarts_exhausted(MAX_LIST_PAGE_RESTARTS), "the restart budget stays bounded");
    assert_eq!(MAX_LIST_PAGE_RESTARTS, 2);
}

#[test]
fn a_failed_list_restart_retries_from_zero_and_blocks_paging_until_it_succeeds() {
    assert_eq!(failed_restart_retry_offset(true, 100), 0, "a failed offset-zero recovery retries from zero");
    assert_eq!(failed_restart_retry_offset(false, 100), 100, "an ordinary failed page retries at the loaded length");
    assert_eq!(failed_restart_retry_offset(false, 0), 0);
    assert!(paging_blocked_by_failed_restart(true), "automatic paging waits behind the failed restart");
    assert!(!paging_blocked_by_failed_restart(false), "ordinary paging is not blocked");
    assert!(
        failed_page_keeps_restart_pending(true, 0),
        "a repeated offset-zero failure keeps the restart pending for the next retry"
    );
    assert!(failed_page_keeps_restart_pending(false, 0), "a failed first load retries from zero");
    assert!(failed_page_keeps_restart_pending(true, 100), "any failure keeps a pending restart pending");
    assert!(!failed_page_keeps_restart_pending(false, 100), "an ordinary later page failure stays ordinary");
}

#[test]
fn an_artist_pages_albums_while_its_top_restart_is_pending() {
    assert_eq!(
        artist_next_page(200, 230, 100, 230, true),
        Some((200, 100, false)),
        "albums advance at their own offset without touching the stale top list"
    );
    assert_eq!(artist_next_page(200, 230, 230, 230, true), None, "no albums remain and top paging waits");
    assert_eq!(artist_next_page(100, 230, 100, 230, false), Some((100, 100, true)), "both lists page together");
    assert_eq!(artist_next_page(230, 230, 100, 230, false), Some((230, 100, true)), "albums page past the top end");
    assert_eq!(artist_next_page(100, 230, 230, 230, false), Some((100, 230, true)), "top tracks page past albums");
    assert_eq!(artist_next_page(230, 230, 230, 230, false), None, "nothing remains anywhere");
    assert_eq!(artist_next_page(0, 0, 0, 0, true), None, "an empty artist loads nothing");
}

#[test]
fn only_installed_artist_top_tracks_reconcile_star_overrides() {
    assert!(
        artist_page_reconciles_top_tracks(true, 0, 0, false),
        "the first page installs its top tracks and reconciles them"
    );
    assert!(
        artist_page_reconciles_top_tracks(false, 0, 0, false),
        "an offset-zero page installs its top tracks even without advance"
    );
    assert!(
        artist_page_reconciles_top_tracks(true, 100, 100, false),
        "an appended page installs its top tracks and reconciles them"
    );
    assert!(
        !artist_page_reconciles_top_tracks(true, 100, 100, true),
        "a restarting page discards its top tracks until the restart lands"
    );
    assert!(
        !artist_page_reconciles_top_tracks(false, 100, 100, false),
        "album paging past a failed restart discards its top tracks"
    );
}

#[test]
fn a_top_tracks_page_restarts_when_the_ranking_token_changed_at_the_same_total() {
    let held = vec![track("t-1"), track("t-2")];
    let replacement = vec![track("t-3"), track("t-4")];
    assert!(
        top_tracks_page_needs_restart(11, 12, &held, 4, &replacement, 4),
        "a changed ranking token restarts even when the total stays and no held track reappears"
    );
    assert!(
        !top_tracks_page_needs_restart(11, 11, &held, 4, &replacement, 4),
        "the same ranking token keeps appending the next page"
    );
    assert!(
        top_tracks_page_needs_restart(0, 12, &held, 4, &[track("t-2")], 4),
        "an unknown held token falls back to the duplicate check"
    );
    assert!(
        !top_tracks_page_needs_restart(0, 0, &held, 4, &replacement, 4),
        "two unknown tokens keep the steady-total append"
    );
}

#[test]
fn only_installed_playlist_pages_reconcile_star_overrides() {
    assert!(playlist_page_reconciles_stars(PlaylistPageAction::Replace), "offset zero installs its rows");
    assert!(playlist_page_reconciles_stars(PlaylistPageAction::Append), "an appended page installs its rows");
    assert!(
        !playlist_page_reconciles_stars(PlaylistPageAction::Restart),
        "a restarting page discards its rows until the restart lands"
    );
}

#[test]
fn a_removal_applies_only_for_the_submitted_revision_and_view() {
    assert!(playlist_edit_still_current_in_view(Some((7, 3)), 7, 3), "same revision and view applies");
    assert!(
        !playlist_edit_still_current_in_view(Some((7, 4)), 7, 3),
        "same revision under another catalog view reloads instead"
    );
    assert!(!playlist_edit_still_current_in_view(Some((8, 3)), 7, 3), "a moved revision reloads instead");
    assert!(!playlist_edit_still_current_in_view(None, 7, 3), "a gone detail reloads instead");
}

#[test]
fn rows_versions_step_by_one_and_wrap() {
    assert_eq!(next_rows_version(0), 1);
    assert_eq!(next_rows_version(41), 42);
    assert_eq!(next_rows_version(u64::MAX), 0);
}

#[test]
fn a_finished_playlist_deletion_navigates_only_from_that_playlist() {
    assert!(
        playlist_deletion_navigates(&MusicRoute::Playlist("pl-1".to_string()), "pl-1"),
        "the deleted playlist is still current"
    );
    assert!(
        !playlist_deletion_navigates(&MusicRoute::Playlist("pl-2".to_string()), "pl-1"),
        "another playlist is current now"
    );
    assert!(
        !playlist_deletion_navigates(&MusicRoute::Section(MusicSection::Albums), "pl-1"),
        "the user already left to a section"
    );
}

#[test]
fn a_top_tracks_page_restarts_when_the_ranking_shifted() {
    let held = vec![track("t-1"), track("t-2")];
    let shifted = vec![track("t-2"), track("t-3")];
    let fresh = vec![track("t-3"), track("t-4")];
    assert!(
        top_tracks_page_needs_restart(0, 0, &held, 4, &shifted, 4),
        "a track already held reappearing means the ranking moved"
    );
    assert!(top_tracks_page_needs_restart(0, 0, &held, 4, &fresh, 5), "a changed total restarts the ranking");
    assert!(!top_tracks_page_needs_restart(0, 0, &held, 4, &fresh, 4), "new tracks at a steady total append");
    assert!(!top_tracks_page_needs_restart(0, 0, &held, 4, &[], 4), "an empty page at a steady total appends nothing");
}
