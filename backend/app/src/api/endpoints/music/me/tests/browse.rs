use super::*;

#[tokio::test]
async fn album_lists_are_exact_per_sort_and_target() {
    let env = setup_env().await;
    let ids = &env.ids;
    let cases: Vec<(&str, Vec<String>)> = vec![
        ("name", vec![ids.abbey_album.clone(), ids.middle_album.clone(), ids.zoo_album.clone()]),
        ("artist", vec![ids.abbey_album.clone(), ids.zoo_album.clone(), ids.middle_album.clone()]),
        ("year", vec![ids.abbey_album.clone(), ids.zoo_album.clone(), ids.middle_album.clone()]),
        ("frequent", vec![ids.zoo_album.clone(), ids.abbey_album.clone(), ids.middle_album.clone()]),
        ("recent", vec![ids.zoo_album.clone(), ids.middle_album.clone(), ids.abbey_album.clone()]),
    ];
    for (sort, expected) in cases {
        let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/albums?sort={sort}")).await;
        assert_eq!(status, StatusCode::OK, "{sort}: {body}");
        assert_eq!(body["total"], 3, "{sort}");
        assert_eq!(item_ids(&body), expected, "{sort}");
    }
    // Default sort is name.
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&body), vec![ids.abbey_album.clone(), ids.middle_album.clone(), ids.zoo_album.clone()]);
    assert_eq!(body["items"][0]["name"], "Abbey");
    assert_eq!(body["items"][0]["genre"], "Jazz");
    assert_eq!(body["items"][0]["year"], 1969);
    assert_eq!(body["items"][0]["song_count"], 2);
    // Random order differs per call; the full page is the exact set.
    let (status, first) = get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&limit=50").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(first["total"], 3);
    let mut random_ids = item_ids(&first);
    random_ids.sort();
    let mut expected_ids = vec![ids.abbey_album.clone(), ids.middle_album.clone(), ids.zoo_album.clone()];
    expected_ids.sort();
    assert_eq!(random_ids, expected_ids);
    // Mallory only sees the other target album.
    let (status, body) = get(&env.state, &env.mallory, "/api/v1/me/music/albums").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(item_ids(&body), vec![ids.other_album.clone()]);
    assert_eq!(body["total"], 1);
}

#[tokio::test]
async fn album_random_seed_pages_are_stable_and_complete() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, full) = get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&seed=42&limit=50").await;
    assert_eq!(status, StatusCode::OK, "{full}");
    assert_eq!(full["seed"], 42);
    let full_ids = item_ids(&full);
    assert_eq!(full_ids.len(), 3);

    let (status, page_one) =
        get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&seed=42&offset=0&limit=2").await;
    assert_eq!(status, StatusCode::OK, "{page_one}");
    let (status, page_two) =
        get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&seed=42&offset=2&limit=2").await;
    assert_eq!(status, StatusCode::OK, "{page_two}");
    let page_one_ids = item_ids(&page_one);
    let page_two_ids = item_ids(&page_two);
    assert_eq!(page_one_ids.len(), 2);
    assert_eq!(page_two_ids.len(), 1);
    let mut paged = page_one_ids.clone();
    paged.extend(page_two_ids.iter().cloned());
    assert_eq!(paged, full_ids, "seeded pages keep the single-page order");
    let mut union = paged.clone();
    union.sort();
    let mut expected = vec![ids.abbey_album.clone(), ids.middle_album.clone(), ids.zoo_album.clone()];
    expected.sort();
    assert_eq!(union, expected, "pages cover the full set without duplicates");

    // Without a seed the answer carries a fresh one for the next page.
    let (status, first) = get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&offset=0&limit=2").await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let fresh_seed = first["seed"].as_u64().expect("fresh seed in the response");
    let (status, second) =
        get(&env.state, &env.alice, &format!("/api/v1/me/music/albums?sort=random&seed={fresh_seed}&offset=2&limit=2"))
            .await;
    assert_eq!(status, StatusCode::OK, "{second}");
    let mut continued = item_ids(&first);
    continued.extend(item_ids(&second));
    assert_eq!(continued.len(), 3);
    union.clone_from(&continued);
    union.sort();
    assert_eq!(union, expected, "the returned seed continues the same shuffle");

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&seed=nope").await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, serde_json::json!({ "error": "invalid_seed" }));
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/albums?sort=name").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body.get("seed").is_none(), "non-random pages carry no seed: {body}");
}

#[tokio::test]
async fn song_and_artist_lists_are_exact() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=title").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 5);
    assert_eq!(
        item_ids(&body),
        vec![ids.abbey_one.clone(), ids.abbey_two.clone(), ids.alpha.clone(), ids.middle.clone(), ids.zulu.clone()]
    );
    assert_eq!(body["items"][0]["artist"], "Alpha Artist");
    assert_eq!(body["items"][0]["album"], "Abbey");
    assert_eq!(body["items"][0]["album_id"], ids.abbey_album);
    assert_eq!(body["items"][0]["cover_id"], ids.abbey_album, "cover follows the album");
    assert_eq!(body["items"][0]["duration_secs"], 100);
    assert_eq!(body["items"][0]["track_no"], 1);
    assert_eq!(body["items"][0]["play_count"], 5);
    assert_eq!(body["items"][0]["starred"], true);
    assert_eq!(body["items"][4]["rating"], 5, "zulu rating");
    assert_eq!(body["items"][4]["play_count"], 2);
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=artist").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        item_ids(&body),
        vec![ids.abbey_one.clone(), ids.abbey_two.clone(), ids.alpha.clone(), ids.zulu.clone(), ids.middle.clone()]
    );
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=recent").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        item_ids(&body),
        vec![ids.zulu.clone(), ids.middle.clone(), ids.alpha.clone(), ids.abbey_one.clone(), ids.abbey_two.clone()]
    );
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/artists").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 3);
    assert_eq!(
        item_ids(&body),
        vec![
            ids.alpha_artist.clone(),
            ids.beta_artist.clone(),
            env.index.artists().iter().find(|a| a.name.as_ref() == "Solo").expect("solo").id.to_string()
        ]
    );
}

#[tokio::test]
async fn songs_recent_pages_cross_the_played_boundary_exactly() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=recent&offset=3&limit=2").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 5);
    assert_eq!(item_ids(&body), vec![ids.abbey_one.clone(), ids.abbey_two.clone()]);
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/songs?sort=recent&offset=4&limit=2").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(item_ids(&body), vec![ids.abbey_two.clone()]);
    let (status, body) =
        get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}?offset=1&limit=1", ids.beta_artist)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(titles(body["top_tracks"].as_array().expect("top tracks")), vec!["Zulu Song"]);
    let (status, body) =
        get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}?offset=0&limit=1", ids.beta_artist)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(titles(body["top_tracks"].as_array().expect("top tracks")), vec!["Alpha Song"]);
}

#[tokio::test]
async fn detail_routes_return_exact_bodies_and_cross_target_404() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/albums/{}", ids.abbey_album)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["album"]["id"], ids.abbey_album);
    assert_eq!(body["album"]["cover_id"], ids.abbey_album);
    assert_eq!(body["album"]["song_count"], 2);
    assert_eq!(body["album"]["duration_secs"], 210);
    assert_eq!(body["album"]["created_ms"], 1_700_000_100_000_i64);
    assert_eq!(titles(body["tracks"].as_array().expect("tracks")), vec!["Abbey One", "Abbey Two"]);
    assert_eq!(body["tracks"][0]["suffix"], "mp3");
    assert_eq!(body["tracks"][0]["content_type"], "audio/mpeg");

    let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}", ids.beta_artist)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["artist"]["id"], ids.beta_artist);
    assert_eq!(body["artist"]["album_count"], 1);
    assert_eq!(body["albums"].as_array().expect("albums").len(), 1);
    assert_eq!(body["albums"][0]["id"], ids.zoo_album);
    assert_eq!(titles(body["top_tracks"].as_array().expect("top tracks")), vec!["Alpha Song", "Zulu Song"]);

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/genres/Rock").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["genre"], serde_json::json!({ "name": "Rock", "song_count": 2, "album_count": 1 }));
    assert_eq!(body["albums_total"], 1);
    assert_eq!(body["songs_total"], 2);
    assert_eq!(body["albums"][0]["id"], ids.zoo_album);
    assert_eq!(titles(body["songs"].as_array().expect("songs")), vec!["Alpha Song", "Zulu Song"]);
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/genres/rock").await;
    assert_eq!(status, StatusCode::OK, "genre name ignores case: {body}");
    assert_eq!(body["genre"]["name"], "Rock");

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/genres").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["total"], 3);
    let names: Vec<&str> =
        body["items"].as_array().expect("items").iter().map(|item| item["name"].as_str().expect("name")).collect();
    assert_eq!(names, vec!["Jazz", "Pop", "Rock"]);

    // Every detail route answers 404 for ids of the other target
    // and for unknown ids alike.
    let cross: Vec<String> = vec![
        format!("/api/v1/me/music/albums/{}", ids.other_album),
        format!("/api/v1/me/music/artists/{}", ids.other_artist),
        format!("/api/v1/me/music/lyrics/{}", ids.other),
        "/api/v1/me/music/genres/Blues".to_string(),
        "/api/v1/me/music/albums/al-nope".to_string(),
        "/api/v1/me/music/artists/ar-nope".to_string(),
        "/api/v1/me/music/lyrics/tr-nope".to_string(),
        "/api/v1/me/music/genres/Nope".to_string(),
    ];
    for uri in cross {
        let (status, body) = get(&env.state, &env.alice, &uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body, serde_json::json!({ "error": "not_found" }), "{uri}");
    }
    let (status, body) = get(&env.state, &env.mallory, &format!("/api/v1/me/music/albums/{}", ids.abbey_album)).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "reverse direction: {body}");
}

/// A guest-credited track counts for the guest artist even
/// though the album artist owns the album: the guest owns no
/// album, so only a credited-track scan can find the play.
#[test]
fn top_tracks_include_guest_credited_tracks() {
    let mut guest_track = test_track("Guest Song", "Guest Singer", "Zoo");
    guest_track.album_artist = Some("Beta Band".to_string());
    guest_track.duration_secs = Some(120);
    let mut band_track = test_track("Band Song", "Beta Band", "Zoo");
    band_track.duration_secs = Some(130);
    let entries = vec![
        entry("/lib/Beta Band/Zoo/01 - Guest Song.mp3", guest_track),
        entry("/lib/Beta Band/Zoo/02 - Band Song.mp3", band_track),
    ];
    let index = Arc::new(MusicIndex::build(
        &entries,
        &[MusicScanDir {
            path: "/lib".to_string(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        }],
        "The",
    ));
    let track_id = |title: &str| {
        index.tracks().iter().find(|track| track.title.as_ref() == title).expect("fixture track").id.to_string()
    };
    let artist_id = |name: &str| {
        index.artists().iter().find(|artist| artist.name.as_ref() == name).expect("fixture artist").id.to_string()
    };
    let (guest_id, band_id) = (artist_id("Guest Singer"), artist_id("Beta Band"));
    let (guest_track_id, band_track_id) = (track_id("Guest Song"), track_id("Band Song"));
    let view = MusicView::build(
        Arc::clone(&index),
        Arc::new(TargetMusicSet::new([guest_track_id.clone(), band_track_id.clone()])),
    );
    let guest = view.artist_by_id(&guest_id).expect("guest is a visible artist");
    assert_eq!(guest.album_ids.len(), 0, "the guest owns no album");
    let mut data = UserStateData::default();
    data.set_play(guest_track_id.clone(), PlayStat { count: 7, last_ms: 3000 });
    data.set_play(band_track_id.clone(), PlayStat { count: 5, last_ms: 2000 });
    let (guest_ids, guest_total, guest_revision) = top_track_ids(&view, &data, &guest_id, usize::MAX);
    assert_eq!(guest_ids, vec![Arc::from(guest_track_id.as_str())]);
    assert_eq!(guest_total, 1);
    assert_ne!(guest_revision, 0, "a known ranking answers a nonzero token");
    let (band_ids, band_total, band_revision) = top_track_ids(&view, &data, &band_id, usize::MAX);
    assert_eq!(
        band_ids,
        vec![Arc::from(guest_track_id.as_str()), Arc::from(band_track_id.as_str())],
        "the album artist is credited on both tracks and ranks by plays"
    );
    assert_eq!(band_total, 2);
    let (limited_ids, limited_total, limited_revision) = top_track_ids(&view, &data, &guest_id, 0);
    assert_eq!(limited_ids.len(), 0, "a zero limit returns no rows");
    assert_eq!(limited_total, 1);
    assert_eq!(limited_revision, guest_revision, "the token covers the whole ranking, not the returned page");
    data.set_play(band_track_id.clone(), PlayStat { count: 9, last_ms: 4000 });
    let (_, _, changed_revision) = top_track_ids(&view, &data, &band_id, 1);
    assert_ne!(changed_revision, band_revision, "a play change moves the ranking token");
}

/// Swapping ranks two and three at the same play total moves
/// the token and the second track while the leader stays put.
#[test]
fn top_tracks_token_tracks_a_rank_swap_below_the_leader() {
    let mut guest_track = test_track("Guest Song", "Guest Singer", "Zoo");
    guest_track.album_artist = Some("Beta Band".to_string());
    guest_track.duration_secs = Some(120);
    let mut band_track = test_track("Band Song", "Beta Band", "Zoo");
    band_track.duration_secs = Some(130);
    let mut third_track = test_track("Third Song", "Beta Band", "Zoo");
    third_track.duration_secs = Some(140);
    let entries = vec![
        entry("/lib/Beta Band/Zoo/01 - Guest Song.mp3", guest_track),
        entry("/lib/Beta Band/Zoo/02 - Band Song.mp3", band_track),
        entry("/lib/Beta Band/Zoo/03 - Third Song.mp3", third_track),
    ];
    let index = Arc::new(MusicIndex::build(
        &entries,
        &[MusicScanDir {
            path: "/lib".to_string(),
            name: String::new(),
            content_type: LibraryContentType::Music,
            recursive: true,
            name_pattern: String::new(),
        }],
        "The",
    ));
    let track_id = |title: &str| {
        index.tracks().iter().find(|track| track.title.as_ref() == title).expect("fixture track").id.to_string()
    };
    let artist_id = |name: &str| {
        index.artists().iter().find(|artist| artist.name.as_ref() == name).expect("fixture artist").id.to_string()
    };
    let band_id = artist_id("Beta Band");
    let (guest_track_id, band_track_id, third_track_id) =
        (track_id("Guest Song"), track_id("Band Song"), track_id("Third Song"));
    let view = MusicView::build(
        Arc::clone(&index),
        Arc::new(TargetMusicSet::new([guest_track_id.clone(), band_track_id.clone(), third_track_id.clone()])),
    );
    let mut data = UserStateData::default();
    data.set_play(guest_track_id.clone(), PlayStat { count: 7, last_ms: 3000 });
    data.set_play(band_track_id.clone(), PlayStat { count: 5, last_ms: 2000 });
    data.set_play(third_track_id.clone(), PlayStat { count: 3, last_ms: 1000 });
    let (ids, total, token) = top_track_ids(&view, &data, &band_id, usize::MAX);
    assert_eq!(
        ids,
        vec![Arc::from(guest_track_id.as_str()), Arc::from(band_track_id.as_str()), Arc::from(third_track_id.as_str())],
        "plays 7, 5, 3 rank guest, band, third"
    );
    assert_eq!(total, 3);
    assert_ne!(token, 0, "a known ranking answers a nonzero token");
    // Swap ranks two and three at the same total (5 + 3 = 3 + 5);
    // the leader keeps its 7 plays.
    data.set_play(band_track_id.clone(), PlayStat { count: 3, last_ms: 2000 });
    data.set_play(third_track_id.clone(), PlayStat { count: 5, last_ms: 1000 });
    let (swapped_ids, swapped_total, swapped_token) = top_track_ids(&view, &data, &band_id, usize::MAX);
    assert_eq!(swapped_total, 3, "the swap keeps the ranking total");
    assert_ne!(swapped_token, token, "a rank swap below the leader moves the token");
    assert_eq!(
        swapped_ids,
        vec![Arc::from(guest_track_id.as_str()), Arc::from(third_track_id.as_str()), Arc::from(band_track_id.as_str())],
        "the second track becomes the former third at the fixed leader"
    );
}

#[tokio::test]
async fn album_and_artist_details_page_their_sections() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, body) =
        get(&env.state, &env.alice, &format!("/api/v1/me/music/albums/{}?offset=1&limit=1", ids.abbey_album)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tracks_total"], 2);
    assert_eq!(titles(body["tracks"].as_array().expect("tracks")), vec!["Abbey Two"]);
    let (status, body) =
        get(&env.state, &env.alice, &format!("/api/v1/me/music/albums/{}?offset=2&limit=1", ids.abbey_album)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tracks_total"], 2);
    assert_eq!(body["tracks"], serde_json::json!([]));

    let (status, body) = get(
        &env.state,
        &env.alice,
        &format!("/api/v1/me/music/artists/{}?albums_offset=1&albums_limit=1", ids.beta_artist),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["albums_total"], 1);
    assert_eq!(body["albums"], serde_json::json!([]));
    assert_eq!(body["top_tracks_total"], 2);
    assert_eq!(titles(body["top_tracks"].as_array().expect("top tracks")), vec!["Alpha Song", "Zulu Song"]);
}

#[tokio::test]
async fn artist_top_tracks_revision_tracks_the_ranking_across_pages() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (_, body) =
        get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}?offset=0&limit=1", ids.beta_artist)).await;
    let revision = body["top_tracks_revision"].as_u64().expect("ranking token in the artist answer");
    assert_ne!(revision, 0, "the artist answer carries a known ranking token");
    let (_, body) =
        get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}?offset=1&limit=1", ids.beta_artist)).await;
    assert_eq!(
        body["top_tracks_revision"].as_u64(),
        Some(revision),
        "the next top-track page binds to the same ranking snapshot"
    );
    let (_, body) = get(
        &env.state,
        &env.alice,
        &format!("/api/v1/me/music/artists/{}?albums_offset=1&albums_limit=1", ids.beta_artist),
    )
    .await;
    assert_eq!(body["top_tracks_revision"].as_u64(), Some(revision), "album paging alone keeps the ranking snapshot");
    // The leader keeps its seeded plays (alpha count 4); only
    // the track below it moves (zulu count 2 to 3, still
    // second). The token must still change.
    env.state
        .subsonic_users
        .update("music:alice-id", |data| {
            data.set_play(ids.zulu.clone(), PlayStat { count: 3, last_ms: 9_999_999 });
            Ok(())
        })
        .await
        .expect("play commit");
    let (_, body) =
        get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}?offset=1&limit=1", ids.beta_artist)).await;
    let new_revision =
        body["top_tracks_revision"].as_u64().expect("the next page carries its ranking token as a required value");
    assert_ne!(new_revision, 0, "the next page answers a nonzero token");
    assert_ne!(new_revision, revision, "a change below the leader answers a new token on the next page");
    assert_eq!(
        titles(body["top_tracks"].as_array().expect("top tracks")),
        vec!["Zulu Song"],
        "the second track stays zulu below the fixed leader"
    );
    assert_eq!(body["top_tracks_total"], 2, "the ranking total stays at the same value");
    let (_, body) =
        get(&env.state, &env.alice, &format!("/api/v1/me/music/artists/{}?offset=0&limit=1", ids.beta_artist)).await;
    assert_eq!(
        titles(body["top_tracks"].as_array().expect("top tracks")),
        vec!["Alpha Song"],
        "the leader keeps its seeded plays and stays first"
    );
    assert_eq!(
        body["top_tracks_revision"].as_u64().expect("the first page carries its ranking token as a required value"),
        new_revision,
        "the first page returns the exact new token the next page answered"
    );
}

#[tokio::test]
async fn search_sections_are_exact_and_limited_per_section() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/search?q=abbey").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(titles(body["songs"].as_array().expect("songs")), vec!["Abbey One", "Abbey Two"]);
    assert_eq!(body["songs_total"], 2);
    assert_eq!(body["albums"][0]["id"], ids.abbey_album);
    assert_eq!(body["albums_total"], 1);
    assert_eq!(body["artists_total"], 0);
    assert_eq!(body["artists"], serde_json::json!([]));

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/search?q=alpha&limit=1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["songs_total"], 3, "Abbey tracks match by artist name");
    assert_eq!(body["songs"].as_array().expect("songs").len(), 1);
    assert_eq!(body["albums_total"], 1);
    assert_eq!(body["albums"].as_array().expect("albums").len(), 1);
    assert_eq!(body["artists_total"], 1);
    assert_eq!(body["artists"][0]["id"], ids.alpha_artist);

    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/search?q=o").await;
    assert_eq!(status, StatusCode::OK, "one character is enough: {body}");
    assert_eq!(body["songs_total"], 5);
}

#[tokio::test]
async fn home_shelves_are_exact_for_the_seeded_history() {
    let env = setup_env().await;
    let (status, body) = get(&env.state, &env.alice, "/api/v1/me/music/home").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        titles(body["quick_picks"].as_array().expect("quick picks")),
        vec!["Zulu Song", "Abbey Two", "Abbey One", "Middle Song", "Alpha Song"],
        "weight 2, then 1, then 3 plays at 28 days (0.75), then 10 and 14 day old plays"
    );
    let listen_names: Vec<&str> = body["listen_again"]
        .as_array()
        .expect("listen again")
        .iter()
        .map(|item| item["name"].as_str().expect("name"))
        .collect();
    assert_eq!(listen_names, vec!["Abbey", "Zoo", "Middle"]);
    assert_eq!(
        titles(body["forgotten_favourites"].as_array().expect("forgotten")),
        vec!["Abbey One", "Alpha Song", "Abbey Two"]
    );
    let added_names: Vec<&str> = body["recently_added"]
        .as_array()
        .expect("recently added")
        .iter()
        .map(|item| item["name"].as_str().expect("name"))
        .collect();
    assert_eq!(added_names, vec!["Zoo", "Middle", "Abbey"]);
    let genre_names: Vec<&str> =
        body["genres"].as_array().expect("genres").iter().map(|item| item["name"].as_str().expect("name")).collect();
    assert_eq!(genre_names, vec!["Jazz", "Rock", "Pop"]);
    assert_eq!(body["genres"][0]["song_count"], 2);
}

#[tokio::test]
async fn lyrics_synced_plain_and_empty_are_exact() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/lyrics/{}", ids.abbey_one)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["track_id"], ids.abbey_one);
    assert_eq!(body["synced"], true, "the timed sidecar wins over embedded text");
    assert_eq!(body["offset_ms"], 100);
    assert_eq!(
        body["lines"],
        serde_json::json!([
            { "start_ms": 1000, "value": "first" },
            { "start_ms": 2000, "value": "second" },
        ])
    );
    let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/lyrics/{}", ids.abbey_two)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["synced"], false);
    assert_eq!(body["offset_ms"], 0);
    assert_eq!(body["lines"], serde_json::json!([{ "start_ms": null, "value": "plain two" }]));
    let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/lyrics/{}", ids.middle)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["synced"], false);
    assert_eq!(body["lines"], serde_json::json!([]));

    // An entry that was rewritten for another file must not lend its text.
    let index = env.state.music_index.load();
    let track = index.tracks().iter().find(|track| *track.id == *ids.abbey_two).expect("fixture track");
    let tags = index.track_tags(track);
    let uuid = tags.lyrics_entry.as_deref().expect("embedded lyrics are known");
    let mut moved = entry("/elsewhere/other.mp3", test_track("Other", "Other", "Other"));
    moved.uuid = uuid.to_string();
    let MediaMetadata::Music(metadata) = &mut moved.metadata else { unreachable!() };
    metadata.lyrics = Some("foreign".to_string());
    store_test_entries(&env.state, &[moved]);
    let (status, body) = get(&env.state, &env.alice, &format!("/api/v1/me/music/lyrics/{}", ids.abbey_two)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["lines"], serde_json::json!([]));
}

#[test]
fn home_ranking_with_fixed_now_gives_exact_order() {
    let lib = TempDir::new().expect("lib temp dir");
    let (index, _) = build_test_index(lib.path());
    let ids = ids_of(&index);
    let view = MusicView::build(
        Arc::new(index.clone()),
        Arc::new(TargetMusicSet::new([
            ids.abbey_one.clone(),
            ids.abbey_two.clone(),
            ids.alpha.clone(),
            ids.zulu.clone(),
            ids.middle.clone(),
        ])),
    );
    let now = 1_800_000_000_000_i64;
    let mut data = UserStateData::default();
    // Three plays 28 days old weigh 3 * 0.25 = 0.75; two fresh
    // plays weigh 2 and win. Ten plays of an invisible track
    // never rank.
    for _ in 0..3 {
        data.record_recent_play(&ids.abbey_one, now - 28 * DAY);
    }
    for _ in 0..10 {
        data.record_recent_play(&ids.other, now);
    }
    data.record_recent_play(&ids.alpha, now - 14 * DAY);
    for _ in 0..2 {
        data.record_recent_play(&ids.zulu, now);
    }
    data.set_play(ids.abbey_one.clone(), PlayStat { count: 5, last_ms: now - 70 * DAY });
    data.set_play(ids.alpha.clone(), PlayStat { count: 3, last_ms: now - 61 * DAY });
    data.set_play(ids.middle.clone(), PlayStat { count: 9, last_ms: now - 10 * DAY });
    data.set_starred(ids.abbey_one.clone(), now - 90 * DAY);
    data.set_starred(ids.abbey_two.clone(), now - 90 * DAY);
    data.set_starred(ids.middle.clone(), now - 90 * DAY);

    let titles_of = |ids: &[std::sync::Arc<str>]| -> Vec<String> {
        ids.iter().map(|id| view.track_by_id(id.as_ref()).expect("track").title.to_string()).collect()
    };
    assert_eq!(titles_of(&quick_pick_ids(&view, &data, now)), vec!["Zulu Song", "Abbey One", "Alpha Song"]);
    let album_names = |positions: &[usize]| -> Vec<String> {
        positions.iter().map(|position| view.album_by_index(*position).expect("album").name.to_string()).collect()
    };
    assert_eq!(album_names(&listen_again_album_indices(&view, &data)), vec!["Zoo", "Abbey"]);
    assert_eq!(
        titles_of(&forgotten_favourite_ids(&view, &data, now)),
        vec!["Abbey One", "Alpha Song", "Abbey Two"],
        "starred and played enough, idle for 60 days; Middle was played 10 days ago"
    );
    let recent_albums: Vec<usize> = view.albums_by_recent().iter().copied().take(RECENTLY_ADDED_CAP).collect();
    assert_eq!(album_names(&recent_albums), vec!["Zoo", "Middle", "Abbey"]);
    // A play exactly at the 60 day cutoff counts as played
    // within the window and leaves the forgotten list.
    let mut at_cutoff = data.clone();
    at_cutoff.plays.insert(ids.abbey_two.clone(), PlayStat { count: 1, last_ms: now - 60 * DAY });
    assert_eq!(titles_of(&forgotten_favourite_ids(&view, &at_cutoff, now)), vec!["Abbey One", "Alpha Song"]);
}

#[tokio::test]
async fn albums_list_answers_the_same_page_as_json_and_cbor_and_streams() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, headers, bytes) = get_raw(&env.state, &env.alice, "/api/v1/me/music/albums", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("application/json"));
    assert!(headers.get("content-length").is_none(), "the album page streams without a content length");
    let json_page: MusicPageDto<MusicAlbumDto> = serde_json::from_slice(&bytes).expect("json albums parse");
    assert_eq!(json_page.total, 3);
    assert_eq!(json_page.seed, None);
    assert_eq!(
        json_page.items.iter().map(|album| album.id.clone()).collect::<Vec<_>>(),
        vec![ids.abbey_album.clone(), ids.middle_album.clone(), ids.zoo_album.clone()]
    );

    let (status, headers, bytes) =
        get_raw(&env.state, &env.alice, "/api/v1/me/music/albums", Some("application/cbor")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("application/cbor"));
    assert!(headers.get("content-length").is_none(), "the CBOR album page streams too");
    let cbor_page: MusicPageDto<MusicAlbumDto> = shared::utils::bin_deserialize(&bytes).expect("cbor albums parse");
    assert_eq!(cbor_page, json_page, "CBOR and JSON carry the same album page");

    let (status, _, bytes) =
        get_raw(&env.state, &env.alice, "/api/v1/me/music/albums?sort=random&seed=42", Some("application/cbor")).await;
    assert_eq!(status, StatusCode::OK);
    let seeded: MusicPageDto<MusicAlbumDto> = shared::utils::bin_deserialize(&bytes).expect("seeded cbor parses");
    assert_eq!(seeded.seed, Some(42), "the random page carries its seed on the streamed answer");
    assert_eq!(seeded.total, 3);
    assert_eq!(seeded.items.len(), 3);
}

#[tokio::test]
async fn songs_list_answers_the_same_page_as_json_and_cbor() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, headers, bytes) = get_raw(&env.state, &env.alice, "/api/v1/me/music/songs?sort=title", None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("application/json"));
    assert!(headers.get("content-length").is_none(), "the song page streams without a content length");
    let json_page: MusicPageDto<MusicTrackDto> = serde_json::from_slice(&bytes).expect("json songs parse");
    assert_eq!(json_page.total, 5);
    assert_eq!(
        json_page.items.iter().map(|track| track.id.clone()).collect::<Vec<_>>(),
        vec![ids.abbey_one.clone(), ids.abbey_two.clone(), ids.alpha.clone(), ids.middle.clone(), ids.zulu.clone()]
    );

    let (status, headers, bytes) =
        get_raw(&env.state, &env.alice, "/api/v1/me/music/songs?sort=title", Some("application/cbor")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("application/cbor"));
    let cbor_page: MusicPageDto<MusicTrackDto> = shared::utils::bin_deserialize(&bytes).expect("cbor songs parse");
    assert_eq!(cbor_page, json_page, "CBOR and JSON carry the same song page");
}

#[tokio::test]
async fn search_answers_the_same_sections_as_json_and_cbor() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, headers, bytes) = get_raw(&env.state, &env.alice, "/api/v1/me/music/search?q=abbey", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get("content-length").is_none(), "the search answer streams");
    let json_search: MusicSearchDto = serde_json::from_slice(&bytes).expect("json search parses");
    assert_eq!(json_search.songs_total, 2);
    assert_eq!(json_search.albums_total, 1);
    assert_eq!(json_search.artists_total, 0);
    assert_eq!(
        json_search.songs.iter().map(|track| track.id.clone()).collect::<Vec<_>>(),
        vec![ids.abbey_one.clone(), ids.abbey_two.clone()]
    );

    let (status, headers, bytes) =
        get_raw(&env.state, &env.alice, "/api/v1/me/music/search?q=abbey", Some("application/cbor")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(header_text(&headers, "content-type").as_deref(), Some("application/cbor"));
    let cbor_search: MusicSearchDto = shared::utils::bin_deserialize(&bytes).expect("cbor search parses");
    assert_eq!(cbor_search, json_search, "CBOR and JSON carry the same search sections");
}
