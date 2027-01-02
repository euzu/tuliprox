use super::*;

/// Fetcher double answering one canned embed result and recording
/// every requested URL, so import tests never touch the network.
struct FakeEmbedFetcher {
    result: std::sync::Mutex<Result<String, EmbedFetchError>>,
    seen: std::sync::Mutex<Vec<String>>,
}

impl FakeEmbedFetcher {
    fn new(result: Result<String, EmbedFetchError>) -> Self {
        Self { result: std::sync::Mutex::new(result), seen: std::sync::Mutex::new(Vec::new()) }
    }

    fn set(&self, result: Result<String, EmbedFetchError>) { *self.result.lock().expect("result lock") = result; }

    fn seen_urls(&self) -> Vec<String> { self.seen.lock().expect("seen lock").clone() }
}

impl SpotifyEmbedFetcher for FakeEmbedFetcher {
    fn fetch_embed(
        &self,
        url: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, EmbedFetchError>> + Send + '_>> {
        self.seen.lock().expect("seen lock").push(url.to_string());
        let result = self.result.lock().expect("result lock").clone();
        Box::pin(async move { result })
    }
}

/// Fetcher double that commits one playlist edit while the
/// import fetch runs, so tests can land an edit between the
/// revision snapshot and the save.
struct EditingEmbedFetcher {
    state: Arc<AppState>,
    page: std::sync::Mutex<String>,
    edit: std::sync::Mutex<Option<(String, String)>>,
}

impl EditingEmbedFetcher {
    fn new(state: Arc<AppState>, page: String) -> Self {
        Self { state, page: std::sync::Mutex::new(page), edit: std::sync::Mutex::new(None) }
    }

    fn arm_edit(&self, playlist_id: &str, track_id: &str) {
        *self.edit.lock().expect("edit lock") = Some((playlist_id.to_string(), track_id.to_string()));
    }
}

impl SpotifyEmbedFetcher for EditingEmbedFetcher {
    fn fetch_embed(
        &self,
        _url: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, EmbedFetchError>> + Send + '_>> {
        let state = Arc::clone(&self.state);
        let page = self.page.lock().expect("page lock").clone();
        let edit = self.edit.lock().expect("edit lock").take();
        Box::pin(async move {
            if let Some((playlist_id, track_id)) = edit {
                let _ = state
                    .subsonic_users
                    .update("music:alice-id", move |data| {
                        if let Some(playlist) = data.playlists.iter_mut().find(|playlist| playlist.id == playlist_id) {
                            playlist.entries.push(track_id);
                            playlist.bump_revision();
                        }
                        Ok(())
                    })
                    .await;
            }
            Ok(page)
        })
    }
}

/// One playlist mutation committed while an import fetch runs.
enum FetchMutation {
    CreateForSource { playlist_id: String, entries: Vec<String> },
    ReplaceWithSuccessor { old_id: String, new_id: String, entries: Vec<String> },
    Delete { playlist_id: String },
}

/// Fetcher double applying one armed mutation during the fetch,
/// so tests can change the destination between the snapshot
/// before fetching and the save after it.
struct MutatingEmbedFetcher {
    state: Arc<AppState>,
    page: std::sync::Mutex<String>,
    mutation: std::sync::Mutex<Option<FetchMutation>>,
}

impl MutatingEmbedFetcher {
    fn new(state: Arc<AppState>, page: String) -> Self {
        Self { state, page: std::sync::Mutex::new(page), mutation: std::sync::Mutex::new(None) }
    }

    fn arm(&self, mutation: FetchMutation) { *self.mutation.lock().expect("mutation lock") = Some(mutation); }

    fn source_playlist(id: &str, entries: Vec<String>) -> PlaylistData {
        PlaylistData {
            id: id.to_string(),
            name: "Concurrent".to_string(),
            comment: None,
            public: false,
            created_ms: 1,
            changed_ms: 1,
            entries,
            source_url: Some(IMPORT_PLAYLIST_SOURCE.to_string()),
            order: 99,
            revision: 1,
        }
    }
}

impl SpotifyEmbedFetcher for MutatingEmbedFetcher {
    fn fetch_embed(
        &self,
        _url: &str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, EmbedFetchError>> + Send + '_>> {
        let state = Arc::clone(&self.state);
        let page = self.page.lock().expect("page lock").clone();
        let mutation = self.mutation.lock().expect("mutation lock").take();
        Box::pin(async move {
            if let Some(mutation) = mutation {
                let _ = state
                    .subsonic_users
                    .update("music:alice-id", move |data| {
                        match mutation {
                            FetchMutation::CreateForSource { playlist_id, entries } => {
                                data.upsert_playlist(Self::source_playlist(&playlist_id, entries));
                            }
                            FetchMutation::ReplaceWithSuccessor { old_id, new_id, entries } => {
                                data.playlists.retain(|playlist| playlist.id != old_id);
                                data.upsert_playlist(Self::source_playlist(&new_id, entries));
                            }
                            FetchMutation::Delete { playlist_id } => {
                                data.playlists.retain(|playlist| playlist.id != playlist_id);
                            }
                        }
                        Ok(())
                    })
                    .await;
            }
            Ok(page)
        })
    }
}

fn import_router_with_fetcher(state: &Arc<AppState>, fetcher: Arc<dyn SpotifyEmbedFetcher>) -> axum::Router {
    crate::api::endpoints::me_player_api::me_player_api_register("")
        .layer(axum::extract::Extension(fetcher))
        .layer(axum::extract::connect_info::MockConnectInfo(SocketAddr::from(([127, 0, 0, 1], 12345))))
        .with_state(Arc::clone(state))
}

async fn import_call(
    state: &Arc<AppState>,
    fake: &Arc<FakeEmbedFetcher>,
    token: &str,
    body: serde_json::Value,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    import_call_with_fetcher(state, fake.clone(), token, body).await
}

async fn import_call_with_fetcher(
    state: &Arc<AppState>,
    fetcher: Arc<dyn SpotifyEmbedFetcher>,
    token: &str,
    body: serde_json::Value,
) -> (StatusCode, HeaderMap, serde_json::Value) {
    let request = Request::builder()
        .method("POST")
        .uri("/api/v1/me/music/import/spotify")
        .header("Authorization", format!("Bearer {token}"))
        .header("Content-Type", "application/json")
        .body(Body::from(body.to_string()))
        .expect("request builds");
    let response = import_router_with_fetcher(state, fetcher).oneshot(request).await.expect("router answers");
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = to_bytes(response.into_body(), 10_000_000).await.expect("body reads");
    let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
    (status, headers, value)
}

/// One embed page with the given name, kind and (title, subtitle,
/// duration ms) tracks.
fn spotify_page(name: &str, kind: &str, tracks: &[(&str, &str, u64)]) -> String {
    let list: Vec<serde_json::Value> = tracks
        .iter()
        .map(|(title, subtitle, duration)| {
            serde_json::json!({ "title": title, "subtitle": subtitle, "duration": duration })
        })
        .collect();
    let doc = serde_json::json!({
        "props": {"pageProps": {"state": {"data": {"entity": {"name": name, "type": kind, "trackList": list}}}}}
    });
    format!(r#"<html><head><script id="__NEXT_DATA__" type="application/json">{doc}</script></head></html>"#)
}

const IMPORT_PLAYLIST_ID: &str = "0123456789ABCDEFGHIJKL";
const IMPORT_PLAYLIST_LINK: &str = "https://open.spotify.com/playlist/0123456789ABCDEFGHIJKL?si=xyz";
const IMPORT_PLAYLIST_EMBED: &str = "https://open.spotify.com/embed/playlist/0123456789ABCDEFGHIJKL";
const IMPORT_PLAYLIST_SOURCE: &str = "https://open.spotify.com/playlist/0123456789ABCDEFGHIJKL";

async fn alice_playlists(env: &Env) -> Vec<PlaylistData> {
    env.state.subsonic_users.snapshot("music:alice-id").await.expect("alice state").playlists
}

#[tokio::test]
async fn spotify_import_bad_links_answer_400_without_fetch_or_budget() {
    let env = setup_env().await;
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page("Mix", "playlist", &[]))));
    let cases: Vec<(String, &str)> = vec![
        (format!("https://example.com/playlist/{IMPORT_PLAYLIST_ID}"), "invalid_link"),
        ("https://open.spotify.com/playlist/short".to_string(), "invalid_id"),
        (format!("https://open.spotify.com/track/{IMPORT_PLAYLIST_ID}"), "unsupported_kind"),
    ];
    for (link, code) in cases {
        let (status, _, body) =
            import_call(&env.state, &fake, &env.alice, serde_json::json!({ "link": link, "preview": true })).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{code}: {body}");
        assert_eq!(body, serde_json::json!({ "error": code }));
    }
    assert!(fake.seen_urls().is_empty(), "bad links never fetch: {:?}", fake.seen_urls());
    // A bad link spends no rate budget: the next valid call passes.
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn spotify_import_second_call_within_ten_seconds_answers_429() {
    let env = setup_env().await;
    let fake =
        Arc::new(FakeEmbedFetcher::new(Ok(spotify_page("Mix", "playlist", &[("Abbey One", "Alpha Artist", 100_000)]))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let (status, headers, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
    )
    .await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "rate_limited", "retry_after_secs": 10 }));
    assert_eq!(header_text(&headers, "retry-after").as_deref(), Some("10"));
    assert_eq!(fake.seen_urls(), vec![IMPORT_PLAYLIST_EMBED.to_string()], "the 429 call never fetches");
}

#[tokio::test]
async fn spotify_import_fetch_and_schema_errors_answer_502() {
    let env = setup_env().await;
    let fake = Arc::new(FakeEmbedFetcher::new(Err(EmbedFetchError::Upstream)));
    let cases: Vec<(Result<String, EmbedFetchError>, &str)> = vec![
        (Err(EmbedFetchError::Upstream), "upstream"),
        (Err(EmbedFetchError::TooLarge), "too_large"),
        (Ok("<html><body>no data here</body></html>".to_string()), "schema_changed"),
    ];
    for (result, code) in cases {
        fake.set(result);
        env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
        let (status, _, body) = import_call(
            &env.state,
            &fake,
            &env.alice,
            serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{code}: {body}");
        assert_eq!(body, serde_json::json!({ "error": code }));
    }
}
#[tokio::test]
async fn spotify_import_preview_is_exact_per_target_and_saves_nothing() {
    let env = setup_env().await;
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
        "Morning Mix",
        "playlist",
        &[
            ("Abbey One", "Alpha Artist", 100_000),
            ("Missing Song", "Nobody", 50_000),
            ("Other Song", "Other Artist", 80_000),
            ("Abbey One", "Alpha Artist", 100_000),
        ],
    ))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "Morning Mix");
    assert_eq!(body["kind"], "playlist");
    assert_eq!(body["total"], 4);
    assert_eq!(body["found"], 2);
    assert_eq!(body["truncated"], false);
    assert_eq!(body["playlist_id"], serde_json::Value::Null);
    assert_eq!(body["matched"].as_array().expect("matched array").len(), 2);
    assert_eq!(body["matched"][0]["index"], 0);
    assert_eq!(body["matched"][0]["id"], env.ids.abbey_one);
    assert_eq!(body["matched"][0]["title"], "Abbey One");
    assert_eq!(body["matched"][1]["index"], 3, "a track matched twice stays twice");
    assert_eq!(body["matched"][1]["id"], env.ids.abbey_one);
    assert_eq!(
        body["missing"],
        serde_json::json!([
            { "index": 1, "title": "Missing Song", "artists": ["Nobody"], "duration_ms": 50000 },
            { "index": 2, "title": "Other Song", "artists": ["Other Artist"], "duration_ms": 80000 },
        ])
    );
    assert_eq!(fake.seen_urls(), vec![IMPORT_PLAYLIST_EMBED.to_string()]);
    let stored = alice_playlists(&env).await;
    assert_eq!(stored.len(), 2, "a preview saves nothing");
    assert!(stored.iter().all(|playlist| playlist.source_url.is_none()));

    // Mallory sees the other target: only the other-target track matches.
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.mallory,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["found"], 1);
    assert_eq!(body["matched"][0]["index"], 2);
    assert_eq!(body["matched"][0]["id"], env.ids.other);
    let missing_indexes: Vec<u64> = body["missing"]
        .as_array()
        .expect("missing array")
        .iter()
        .map(|entry| entry["index"].as_u64().expect("missing index"))
        .collect();
    assert_eq!(missing_indexes, vec![0, 1, 3]);
}

#[tokio::test]
async fn spotify_import_save_creates_one_playlist_in_source_order() {
    let env = setup_env().await;
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
        "Morning Mix",
        "playlist",
        &[
            ("Abbey One", "Alpha Artist", 100_000),
            ("Missing Song", "Nobody", 50_000),
            ("Abbey One", "Alpha Artist", 100_000),
            ("Middle Song", "Solo", 90_000),
        ],
    ))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false, "playlist_name": "My Import" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 4);
    assert_eq!(body["found"], 3);
    let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();
    let stored = alice_playlists(&env).await;
    assert_eq!(stored.len(), 3, "exactly one playlist was created");
    let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("saved playlist stored");
    assert_eq!(saved.name, "My Import");
    assert!(!saved.public);
    assert_eq!(
        saved.entries,
        vec![env.ids.abbey_one.clone(), env.ids.abbey_one.clone(), env.ids.middle.clone()],
        "entries keep source order and duplicates"
    );
    assert_eq!(saved.source_url.as_deref(), Some(IMPORT_PLAYLIST_SOURCE));
    let (status, detail) = get(&env.state, &env.alice, &format!("/api/v1/me/music/playlists/{playlist_id}")).await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["source_url"], IMPORT_PLAYLIST_SOURCE);
    let track_ids: Vec<String> = detail["items"]
        .as_array()
        .expect("detail tracks")
        .iter()
        .map(|track| track["id"].as_str().expect("track id").to_string())
        .collect();
    assert_eq!(track_ids, saved.entries);
}

#[tokio::test]
async fn spotify_import_reimport_replaces_entries_and_keeps_id_name_public() {
    let env = setup_env().await;
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
        "First Page",
        "playlist",
        &[("Abbey One", "Alpha Artist", 100_000)],
    ))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false, "playlist_name": "First Name" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();

    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/playlists/{playlist_id}/ops"),
        Some(serde_json::json!({ "ops": [{ "op": "set_public", "public": true }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["public"], true);
    assert!(body.get("tracks").is_none(), "the ops answer carries no track list: {body}");
    assert!(body.get("items").is_none(), "the ops answer carries no item list: {body}");

    fake.set(Ok(spotify_page(
        "Second Page",
        "playlist",
        &[("Middle Song", "Solo", 90_000), ("Abbey Two", "Alpha Artist", 110_000)],
    )));
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false, "playlist_name": "Other Name" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["playlist_id"], playlist_id, "re-import keeps the playlist id");
    assert_eq!(body["name"], "Second Page");
    let stored = alice_playlists(&env).await;
    assert_eq!(stored.len(), 3, "re-import creates no second playlist");
    let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("kept playlist stored");
    assert_eq!(saved.name, "First Name", "re-import keeps the name");
    assert!(saved.public, "re-import keeps the public flag");
    assert_eq!(saved.entries, vec![env.ids.middle.clone(), env.ids.abbey_two.clone()]);
    assert_eq!(saved.source_url.as_deref(), Some(IMPORT_PLAYLIST_SOURCE));
}

#[tokio::test]
async fn spotify_import_destination_must_name_the_playlist_of_the_submitted_source() {
    let env = setup_env().await;
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
        "First Page",
        "playlist",
        &[("Abbey One", "Alpha Artist", 100_000)],
    ))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false, "playlist_name": "First Name" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();
    let count = alice_playlists(&env).await.len();

    // A destination bound to another source answers 409 and
    // stores nothing.
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({
            "link": "https://open.spotify.com/album/ZYXWVUTSRQPONMLKJIHGFE",
            "preview": false,
            "destination_playlist_id": playlist_id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "import_destination_mismatch" }));
    assert_eq!(alice_playlists(&env).await.len(), count, "the mismatched save created no playlist");

    // An unknown destination answers the same 409.
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({
            "link": IMPORT_PLAYLIST_LINK,
            "preview": false,
            "destination_playlist_id": "pl-nope",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "import_destination_mismatch" }));

    // The named playlist of the submitted source takes the new
    // entries and keeps its id.
    fake.set(Ok(spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)])));
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({
            "link": IMPORT_PLAYLIST_LINK,
            "preview": false,
            "destination_playlist_id": playlist_id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["playlist_id"], playlist_id, "the save names the destination playlist");
    let stored = alice_playlists(&env).await;
    assert_eq!(stored.len(), count, "the bound save created no second playlist");
    let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
    assert_eq!(saved.entries, vec![env.ids.middle.clone()]);
}

#[tokio::test]
async fn spotify_reimport_with_a_stale_destination_revision_answers_superseded() {
    let env = setup_env().await;
    let ids = &env.ids;
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
        "First Page",
        "playlist",
        &[("Abbey One", "Alpha Artist", 100_000)],
    ))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();

    // A later edit grows the revision past the one a
    // re-import read before fetching.
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        &format!("/api/v1/me/music/playlists/{playlist_id}/ops"),
        Some(serde_json::json!({ "ops": [{ "op": "append", "track_ids": [ids.zulu] }] })),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["revision"], 2);
    let edited = vec![ids.abbey_one.clone(), ids.zulu.clone()];

    fake.set(Ok(spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)])));
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({
            "link": IMPORT_PLAYLIST_LINK,
            "preview": false,
            "destination_playlist_id": playlist_id,
            "destination_revision": 1,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
    let stored = alice_playlists(&env).await;
    let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
    assert_eq!(saved.entries, edited, "the superseded re-import stored nothing");
    assert_eq!(saved.revision, 2);

    // The same stale revision without a destination id
    // answers the same 409 for the playlist the source names.
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false, "destination_revision": 1 }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
    let stored = alice_playlists(&env).await;
    let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
    assert_eq!(saved.entries, edited, "the source-resolved superseded re-import stored nothing");

    // The current revision takes the new entries.
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({
            "link": IMPORT_PLAYLIST_LINK,
            "preview": false,
            "destination_playlist_id": playlist_id,
            "destination_revision": 2,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["playlist_id"], playlist_id);
    let stored = alice_playlists(&env).await;
    let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
    assert_eq!(saved.entries, vec![ids.middle.clone()]);
    assert_eq!(saved.revision, 3);

    // Without an existing playlist for the source the
    // revision blocks nothing and the save still creates.
    fake.set(Ok(spotify_page("Blue in Green", "album", &[("Abbey One", "Alpha Artist", 100_000)])));
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({
            "link": "https://open.spotify.com/album/ZYXWVUTSRQPONMLKJIHGFE",
            "preview": false,
            "destination_revision": 9,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(body["playlist_id"].as_str().is_some(), "the create save names its playlist: {body}");
}

#[tokio::test]
async fn spotify_reimport_without_revision_detects_an_edit_during_fetch() {
    let env = setup_env().await;
    let ids = &env.ids;
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
        "First Page",
        "playlist",
        &[("Abbey One", "Alpha Artist", 100_000)],
    ))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();

    // An edit landing while the fetch runs must stop a
    // destination-bound re-import that sent no revision: the
    // server snapshot predates the edit, so the commit finds
    // a newer revision and stores nothing.
    let editing = Arc::new(EditingEmbedFetcher::new(
        Arc::clone(&env.state),
        spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)]),
    ));
    editing.arm_edit(&playlist_id, &ids.zulu);
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let fetcher: Arc<dyn SpotifyEmbedFetcher> = editing.clone();
    let (status, _, body) = import_call_with_fetcher(
        &env.state,
        fetcher.clone(),
        &env.alice,
        serde_json::json!({
            "link": IMPORT_PLAYLIST_LINK,
            "preview": false,
            "destination_playlist_id": playlist_id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
    let stored = alice_playlists(&env).await;
    let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
    assert_eq!(saved.entries, vec![ids.abbey_one.clone(), ids.zulu.clone()], "the edit during fetch stays intact");
    assert_eq!(saved.revision, 2);

    // The same interleaved edit stops a source-resolved
    // re-import that sent neither destination nor revision.
    editing.arm_edit(&playlist_id, &ids.middle);
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let (status, _, body) = import_call_with_fetcher(
        &env.state,
        fetcher.clone(),
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
    let stored = alice_playlists(&env).await;
    let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
    assert_eq!(
        saved.entries,
        vec![ids.abbey_one.clone(), ids.zulu.clone(), ids.middle.clone()],
        "the second edit during fetch stays intact"
    );
    assert_eq!(saved.revision, 3);

    // A revision sent by the client wins over the snapshot:
    // revision 1 is stale against the stored 3 even though a
    // fresh snapshot would read 3.
    fake.set(Ok(spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)])));
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({
            "link": IMPORT_PLAYLIST_LINK,
            "preview": false,
            "destination_playlist_id": playlist_id,
            "destination_revision": 1,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));

    // Without an interleaved edit both branches still save.
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({
            "link": IMPORT_PLAYLIST_LINK,
            "preview": false,
            "destination_playlist_id": playlist_id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["playlist_id"], playlist_id);
    let stored = alice_playlists(&env).await;
    let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
    assert_eq!(saved.entries, vec![ids.middle.clone()]);
    assert_eq!(saved.revision, 4);

    fake.set(Ok(spotify_page("First Page", "playlist", &[("Abbey One", "Alpha Artist", 100_000)])));
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["playlist_id"], playlist_id);
    let stored = alice_playlists(&env).await;
    let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("destination stored");
    assert_eq!(saved.entries, vec![ids.abbey_one.clone()]);
    assert_eq!(saved.revision, 5);
}

#[tokio::test]
async fn spotify_source_save_answers_superseded_when_a_playlist_appears_during_fetch() {
    let env = setup_env().await;
    let ids = &env.ids;
    let baseline = alice_playlists(&env).await.len();
    let fetcher = Arc::new(MutatingEmbedFetcher::new(
        Arc::clone(&env.state),
        spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)]),
    ));
    fetcher.arm(FetchMutation::CreateForSource {
        playlist_id: "pl-concurrent".to_string(),
        entries: vec![ids.zulu.clone()],
    });
    let fetcher: Arc<dyn SpotifyEmbedFetcher> = fetcher;
    let (status, _, body) = import_call_with_fetcher(
        &env.state,
        fetcher,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
    let stored = alice_playlists(&env).await;
    assert_eq!(stored.len(), baseline + 1, "only the concurrent playlist was added");
    let concurrent = stored.iter().find(|playlist| playlist.id == "pl-concurrent").expect("concurrent stored");
    assert_eq!(concurrent.entries, vec![ids.zulu.clone()], "the concurrent playlist stays intact");
    assert_eq!(concurrent.revision, 1);
}

#[tokio::test]
async fn spotify_source_save_answers_superseded_when_the_destination_is_replaced_during_fetch() {
    let env = setup_env().await;
    let ids = &env.ids;
    let baseline = alice_playlists(&env).await.len();
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
        "First Page",
        "playlist",
        &[("Abbey One", "Alpha Artist", 100_000)],
    ))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();

    let fetcher = Arc::new(MutatingEmbedFetcher::new(
        Arc::clone(&env.state),
        spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)]),
    ));
    fetcher.arm(FetchMutation::ReplaceWithSuccessor {
        old_id: playlist_id.clone(),
        new_id: "pl-successor".to_string(),
        entries: vec![ids.zulu.clone()],
    });
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let fetcher: Arc<dyn SpotifyEmbedFetcher> = fetcher;
    let (status, _, body) = import_call_with_fetcher(
        &env.state,
        fetcher,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
    let stored = alice_playlists(&env).await;
    assert_eq!(stored.len(), baseline + 1, "the seeded playlists plus the successor");
    let successor = stored.iter().find(|playlist| playlist.id == "pl-successor").expect("successor stored");
    assert_eq!(successor.entries, vec![ids.zulu.clone()], "the successor entries stay intact");
    assert_eq!(successor.revision, 1);
    assert!(stored.iter().all(|playlist| playlist.id != playlist_id), "the replaced destination stays deleted");
}

#[tokio::test]
async fn spotify_source_save_answers_superseded_when_the_destination_is_deleted_during_fetch() {
    let env = setup_env().await;
    let baseline = alice_playlists(&env).await.len();
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
        "First Page",
        "playlist",
        &[("Abbey One", "Alpha Artist", 100_000)],
    ))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();

    let fetcher = Arc::new(MutatingEmbedFetcher::new(
        Arc::clone(&env.state),
        spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)]),
    ));
    fetcher.arm(FetchMutation::Delete { playlist_id });
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let fetcher: Arc<dyn SpotifyEmbedFetcher> = fetcher;
    let (status, _, body) = import_call_with_fetcher(
        &env.state,
        fetcher,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
    assert_eq!(alice_playlists(&env).await.len(), baseline, "the deleted destination is not recreated");
}

#[tokio::test]
async fn spotify_named_save_answers_superseded_when_the_destination_is_deleted_during_fetch() {
    let env = setup_env().await;
    let baseline = alice_playlists(&env).await.len();
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
        "First Page",
        "playlist",
        &[("Abbey One", "Alpha Artist", 100_000)],
    ))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();

    let fetcher = Arc::new(MutatingEmbedFetcher::new(
        Arc::clone(&env.state),
        spotify_page("Second Page", "playlist", &[("Middle Song", "Solo", 90_000)]),
    ));
    fetcher.arm(FetchMutation::Delete { playlist_id: playlist_id.clone() });
    env.state.auth.spotify_import_limiter.clear_for_test("music:alice-id");
    let fetcher: Arc<dyn SpotifyEmbedFetcher> = fetcher;
    let (status, _, body) = import_call_with_fetcher(
        &env.state,
        fetcher,
        &env.alice,
        serde_json::json!({
            "link": IMPORT_PLAYLIST_LINK,
            "preview": false,
            "destination_playlist_id": playlist_id,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body, serde_json::json!({ "error": "playlist_superseded" }));
    assert_eq!(alice_playlists(&env).await.len(), baseline, "the deleted destination is not recreated");
}

#[tokio::test]
async fn spotify_import_album_creates_a_playlist() {
    let env = setup_env().await;
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
        "Blue in Green",
        "album",
        &[("Abbey One", "Alpha Artist", 100_000)],
    ))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": "spotify:album:ZYXWVUTSRQPONMLKJIHGFE", "preview": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["kind"], "album");
    assert_eq!(body["name"], "Blue in Green");
    let playlist_id = body["playlist_id"].as_str().expect("saved playlist id").to_string();
    assert_eq!(fake.seen_urls(), vec!["https://open.spotify.com/embed/album/ZYXWVUTSRQPONMLKJIHGFE".to_string()]);
    let stored = alice_playlists(&env).await;
    let saved = stored.iter().find(|playlist| playlist.id == playlist_id).expect("album playlist stored");
    assert_eq!(saved.name, "Blue in Green");
    assert_eq!(saved.entries, vec![env.ids.abbey_one.clone()]);
    assert_eq!(saved.source_url.as_deref(), Some("https://open.spotify.com/album/ZYXWVUTSRQPONMLKJIHGFE"));
}

#[tokio::test]
async fn spotify_import_truncated_flag_passes_through() {
    let env = setup_env().await;
    let mut owned: Vec<(String, String, u64)> = vec![("Abbey One".to_string(), "Alpha Artist".to_string(), 100_000)];
    for index in 1..100 {
        owned.push((format!("Filler {index}"), "Nobody".to_string(), 1000));
    }
    let tracks: Vec<(&str, &str, u64)> =
        owned.iter().map(|(title, artist, duration)| (title.as_str(), artist.as_str(), *duration)).collect();
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page("Big Mix", "playlist", &tracks))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({ "link": IMPORT_PLAYLIST_LINK, "preview": true }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["total"], 100);
    assert_eq!(body["found"], 1);
    assert_eq!(body["truncated"], true);
    assert_eq!(body["missing"].as_array().expect("missing array").len(), 99);
    assert_eq!(body["missing"][0]["index"], 1);
    assert_eq!(body["missing"][98]["index"], 99);
}

#[tokio::test]
async fn bound_spotify_save_ignores_the_unused_name() {
    let env = setup_env().await;
    let ids = &env.ids;
    let source_url = "https://open.spotify.com/playlist/dest1";
    let first = ids.abbey_one.clone();
    env.state
        .subsonic_users
        .update("music:alice-id", move |data| {
            data.upsert_playlist(PlaylistData {
                id: "pl-dest".to_string(),
                name: "Dest Old".to_string(),
                comment: None,
                public: false,
                created_ms: 1_000,
                changed_ms: 2_000,
                entries: vec![first],
                source_url: Some(source_url.to_string()),
                order: 99,
                revision: 0,
            });
            Ok(())
        })
        .await
        .expect("seed destination");
    let view = env.state.music_view("main", env.state.music_index.load()).await;
    let access = MusicAccess {
        key: "music:alice-id".to_string(),
        epoch: env.state.subsonic_users.epoch("music:alice-id"),
        view,
    };
    let long_name = "x".repeat(257);
    let entries = vec![ids.zulu.clone()];

    // An unknown or mismatched named destination classifies
    // as a rejection before any fetch, so no save plan exists
    // for it and the unused name never reaches a check.
    let seeded = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    assert_eq!(
        spotify_destination_class(&seeded, Some("pl-nope"), None, source_url),
        SpotifyDestinationClass::Reject,
        "an unknown destination id rejects"
    );
    assert_eq!(
        spotify_destination_class(&seeded, Some("pl-nope"), Some(0), source_url),
        SpotifyDestinationClass::Reject,
        "an unknown destination id rejects with a sent revision too"
    );
    assert_eq!(
        spotify_destination_class(&seeded, Some("pl-dest"), None, "https://open.spotify.com/playlist/other1"),
        SpotifyDestinationClass::Reject,
        "a named destination with another source rejects"
    );
    assert_eq!(
        spotify_destination_class(&seeded, Some("pl-dest"), None, source_url),
        SpotifyDestinationClass::Plan(SpotifyDestination::Bound {
            playlist_id: "pl-dest".to_string(),
            revision: 0,
            named: true
        }),
        "a named destination with this source binds at its stored revision"
    );
    assert_eq!(
        spotify_destination_class(&seeded, None, None, source_url),
        SpotifyDestinationClass::Plan(SpotifyDestination::Bound {
            playlist_id: "pl-dest".to_string(),
            revision: 0,
            named: false
        }),
        "the source playlist binds unnamed"
    );
    assert_eq!(
        spotify_destination_class(&seeded, None, None, "https://open.spotify.com/playlist/new1"),
        SpotifyDestinationClass::Plan(SpotifyDestination::Create),
        "an unknown source creates"
    );

    // A matching destination saves without a name check.
    let saved_id = save_spotify_playlist(
        &env.state,
        &access,
        &long_name,
        source_url,
        entries.clone(),
        SpotifyDestination::Bound { playlist_id: "pl-dest".to_string(), revision: 0, named: true },
    )
    .await
    .expect("bound save keeps the destination");
    assert_eq!(saved_id, "pl-dest", "the bound save keeps the destination");
    let snapshot = env.state.subsonic_users.snapshot("music:alice-id").await.expect("snapshot");
    let saved = snapshot.playlists.iter().find(|playlist| playlist.id == saved_id).expect("saved playlist");
    assert_eq!(saved.name, "Dest Old", "the bound save never uses the submitted name");
    assert_eq!(saved.entries, entries);

    // Creating a playlist still checks the name it uses.
    let result = save_spotify_playlist(
        &env.state,
        &access,
        &long_name,
        "https://open.spotify.com/playlist/new1",
        entries.clone(),
        SpotifyDestination::Create,
    )
    .await;
    let response = result.expect_err("creation checks its name");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let bytes = to_bytes(response.into_body(), 100_000).await.expect("error body reads");
    let body: serde_json::Value = serde_json::from_slice(&bytes).expect("error json");
    assert_eq!(body, serde_json::json!({ "error": "name exceeds 256 characters" }));
}

#[tokio::test]
async fn spotify_absent_named_destination_mismatches_without_fetching() {
    let env = setup_env().await;
    let fake = Arc::new(FakeEmbedFetcher::new(Err(EmbedFetchError::Upstream)));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({
            "link": IMPORT_PLAYLIST_LINK,
            "preview": false,
            "destination_playlist_id": "pl-nope",
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        serde_json::json!({ "error": "import_destination_mismatch" }),
        "an already absent named destination mismatches before any fetch"
    );
    assert!(fake.seen_urls().is_empty(), "the embed is never fetched: {:?}", fake.seen_urls());
}

#[tokio::test]
async fn spotify_named_destination_with_wrong_source_mismatches_without_fetching() {
    let env = setup_env().await;
    let ids = &env.ids;
    let (status, body) = call_jwt(
        &env.state,
        &env.alice,
        "POST",
        "/api/v1/me/music/playlists",
        Some(serde_json::json!({ "name": "Plain", "track_ids": [ids.alpha] })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let playlist_id = body["id"].as_str().expect("playlist id").to_string();
    let fake = Arc::new(FakeEmbedFetcher::new(Err(EmbedFetchError::Upstream)));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({
            "link": IMPORT_PLAYLIST_LINK,
            "preview": false,
            "destination_playlist_id": playlist_id.clone(),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        serde_json::json!({ "error": "import_destination_mismatch" }),
        "a named destination without the Spotify source mismatches before fetching"
    );
    assert!(fake.seen_urls().is_empty(), "the embed is never fetched: {:?}", fake.seen_urls());
    let snapshot = alice_playlists(&env).await;
    let destination =
        snapshot.iter().find(|playlist| playlist.id == playlist_id).expect("the named playlist is still there");
    assert_eq!(destination.entries, [ids.alpha.as_str()], "the destination keeps its rows");
}

#[tokio::test]
async fn spotify_unknown_destination_with_revision_answers_mismatch() {
    let env = setup_env().await;
    let fake = Arc::new(FakeEmbedFetcher::new(Ok(spotify_page(
        "First Page",
        "playlist",
        &[("Abbey One", "Alpha Artist", 100_000)],
    ))));
    let (status, _, body) = import_call(
        &env.state,
        &fake,
        &env.alice,
        serde_json::json!({
            "link": IMPORT_PLAYLIST_LINK,
            "preview": false,
            "destination_playlist_id": "pl-nope",
            "destination_revision": 7,
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(
        body,
        serde_json::json!({ "error": "import_destination_mismatch" }),
        "an unknown destination mismatches with or without a revision"
    );
}
