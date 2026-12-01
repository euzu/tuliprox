use super::{assert_replay, bouquet, get, publish_with, router, streams, table, Router, ShortEpgResultDto, StatusCode};
use crate::model::{ConfigInputFlags, ConfigInputOptions};
use shared::model::StreamProperties;
use std::{collections::BTreeSet, sync::Arc};

async fn xmltv(router: &Router) -> String {
    let (status, xml) = get(router, "/xmltv.php?username=alice&password=pass").await;
    assert_eq!(status, StatusCode::OK);
    xml
}

#[derive(serde::Deserialize)]
struct Guide {
    programme: Vec<Row>,
}
#[derive(serde::Deserialize)]
struct Row {
    title: String,
    #[serde(rename = "@catchup-id")]
    replay: Option<String>,
}

#[tokio::test]
async fn vod_catchup_xmltv_uses_the_first_published_output() {
    use crate::model::{M3uTargetOutput, TargetOutput};

    let t = chrono::Utc::now().timestamp() - 7200;
    for (m3u_index, expected) in [(0, "upstream-id-is-not-authority".to_string()), (1, t.to_string())] {
        let dir = tempfile::tempdir().unwrap();
        let (app, target, _) = publish_with(dir.path(), &[(t, t + 1800, "movie/1356670")], |target, _, _, guide| {
            target.output.insert(m3u_index, TargetOutput::M3u(M3uTargetOutput::default()));
            guide.programmes[0].title = Some("Film".into());
        })
        .await;
        let router = router(app, &target, None, None);
        let guide: Guide = quick_xml::de::from_str(&xmltv(&router).await).unwrap();
        let [row] = guide.programme.as_slice() else { panic!("expected one airing") };
        assert_eq!(row.replay.as_deref(), Some(expected.as_str()));
    }
}

#[tokio::test]
async fn vod_catchup_does_not_advertise_a_film_under_another_programmes_title() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    let dir = tempfile::tempdir().unwrap();
    let t = chrono::Utc::now().timestamp() - 7200;
    let (app, target, vid) =
        publish_with(dir.path(), &[(t, t + 1800, ""), (t, t + 1800, "movie/1356670")], |_, _, _, guide| {
            guide.programmes[0].title = Some("Noticias".into());
            guide.programmes[1].title = Some("Película B".into());
        })
        .await;
    let router = router(app, &target, None, None);
    assert_eq!(streams(&router, "live").await[0]["tv_archive_duration"], 7);
    let rows = table(&router, &vid).await.epg_listings;
    assert_eq!(rows.len(), 2);
    let xml: Guide = quick_xml::de::from_str(&xmltv(&router).await).unwrap();
    assert_eq!(xml.programme.len(), 2);
    for (i, title, playable) in [(0, "Noticias", false), (1, "Película B", true)] {
        assert_eq!(rows[i].title, STANDARD.encode(title));
        assert_eq!(rows[i].has_archive, Some(u8::from(playable)));
        assert_eq!(xml.programme[i].title, title);
        assert_eq!(xml.programme[i].replay, playable.then(|| t.to_string()));
    }
    assert_replay(&router, &vid, &t.to_string(), Some("feature")).await;
}

async fn assert_vod_categories_match_streams(router: &Router, count: usize) {
    let films = streams(router, "vod").await;
    let (status, body) = get(router, "/player_api.php?username=alice&password=pass&action=get_vod_categories").await;
    assert_eq!(status, StatusCode::OK);
    let categories: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
    let ids = |rows: &[serde_json::Value]| -> BTreeSet<String> {
        rows.iter().map(|row| row["category_id"].as_str().unwrap().to_owned()).collect()
    };
    assert_eq!(categories.len(), count);
    assert_eq!(ids(&categories), ids(&films));
}

fn add_second_edition(movie: &mut shared::model::XtreamPlaylistItem, inputs: &mut Vec<crate::model::ConfigInput>) {
    movie.input_name = "second edition".into();
    inputs.push(crate::model::ConfigInput { name: movie.input_name.clone(), ..inputs[1].clone() });
    let Some(StreamProperties::Video(video)) = &mut movie.additional_properties else { panic!("expected a movie") };
    video.tmdb = Some(1_356_670);
}

#[tokio::test]
async fn vod_catchup_uses_the_first_current_edition_visible_in_the_user_bouquet() {
    let now = chrono::Utc::now().timestamp();
    let t = now - 7200;
    for memory in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (app, target, vid) = publish_with(
            dir.path(),
            &[(t, t + 1800, "movie/1356670"), (now - 60, now + 1800, "")],
            |target, [_, _, other], inputs, _| {
                target.use_memory_cache = memory;
                add_second_edition(other, inputs);
            },
        )
        .await;
        let original = app.app_config.sources.load_full();
        let router = router(app.clone(), &target, None, None);
        for (primary_active, group, visible_categories, movie) in [
            (true, None, 2, Some("feature")),
            (false, None, 1, Some("preview")),
            (true, Some("Previews"), 1, Some("preview")),
            (false, Some("Movies"), 0, None),
        ] {
            let mut config = (*original).clone();
            Arc::make_mut(&mut config.inputs[1]).enabled = primary_active;
            app.app_config.sources.store(Arc::new(config));
            if let Some(name) = group {
                bouquet(dir.path(), "vod", name);
            }
            assert_vod_categories_match_streams(&router, visible_categories).await;
            assert_eq!(streams(&router, "live").await[0]["tv_archive_duration"], if movie.is_some() { 7 } else { 0 });
            assert_eq!(table(&router, &vid).await.epg_listings[0].has_archive, Some(u8::from(movie.is_some())));
            assert_eq!(xmltv(&router).await.contains(&format!("catchup-id=\"{t}\"")), movie.is_some());
            assert_replay(&router, &vid, &t.to_string(), movie).await;
        }
    }
}

#[tokio::test]
async fn vod_catchup_resolves_mixed_published_links_by_the_edition_the_user_can_play() {
    use crate::repository::{xtream_get_epg_file_path_for_target, xtream_get_storage_path, BPlusTree};
    use shared::model::{EpgChannel, VodMovieIds};
    let now = chrono::Utc::now().timestamp();
    let t = now - 7_200;
    for memory in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (app, target, vid) = publish_with(
            dir.path(),
            &[(t, t + 90, "movie/1356670"), (t, t + 180, "movie/1356670"), (now - 60, now + 1800, "")],
            |target, [_, _, other], inputs, guide| {
                target.use_memory_cache = memory;
                add_second_edition(other, inputs);
                for (p, title) in guide.programmes.iter_mut().zip(["Short slot", "Long slot", "On air"]) {
                    p.title = Some(title.into());
                }
            },
        )
        .await;
        // Mix the supported on-disk representations: the short row names just the second cut;
        // the long row keeps both editions in publication order. Leave the actual movie catalogue intact.
        {
            let storage = xtream_get_storage_path(&app.app_config.config.load(), &target.name).unwrap();
            let path = xtream_get_epg_file_path_for_target(&storage);
            let _guard = app.app_config.file_locks.write_lock(&path).await;
            let key: Arc<str> = "f1.calendar".into();
            let mut tree = BPlusTree::<Arc<str>, EpgChannel>::load(&path).unwrap();
            let mut channel = tree.query(&key).unwrap().clone();
            let [_, second] = channel.programmes[0].vod_movie_ids.as_ref().unwrap().as_slice() else {
                panic!("expected two editions")
            };
            channel.programmes[0].vod_movie_ids = Some(VodMovieIds::One(*second));
            tree.insert(key, channel);
            tree.store_with_index(&path, |_| 0u64).unwrap();
        }
        let original = app.app_config.sources.load_full();
        let router = router(app.clone(), &target, None, None);
        for (group, primary, marked, start_bytes, after_short) in [
            (None, true, [false, false], None, None),
            (Some("Movies"), true, [false, true], Some("feature"), Some("feature")),
            (Some("Previews"), true, [true, true], Some("preview"), Some("preview")),
            (Some("Previews"), false, [true, true], Some("preview"), Some("preview")),
        ] {
            let mut config = (*original).clone();
            Arc::make_mut(&mut config.inputs[1]).enabled = primary;
            app.app_config.sources.store(Arc::new(config));
            if let Some(name) = group {
                bouquet(dir.path(), "vod", name);
            }
            assert_eq!(
                streams(&router, "live").await[0]["tv_archive_duration"],
                if start_bytes.is_some() { 7 } else { 0 }
            );
            let flags: Vec<_> =
                table(&router, &vid).await.epg_listings.into_iter().map(|row| row.has_archive.unwrap()).collect();
            if start_bytes.is_some() {
                assert_eq!(flags, [u8::from(marked[0]), u8::from(marked[1]), 0]);
            } else {
                assert_eq!(flags, [0]);
            }
            let xml: Guide = quick_xml::de::from_str(&xmltv(&router).await).unwrap();
            assert_eq!(xml.programme.len(), 3);
            for (row, playable) in xml.programme.iter().zip([marked[0], marked[1], false]) {
                assert_eq!(row.replay, playable.then(|| t.to_string()), "{} (memory={memory})", row.title);
            }
            assert_replay(&router, &vid, &t.to_string(), start_bytes).await;
            assert_replay(&router, &vid, &(t + 90).to_string(), after_short).await;
        }
    }
}

#[tokio::test]
async fn vod_catchup_unreadable_guide_row_does_not_hide_another_channels_archive() {
    use crate::repository::{xtream_get_epg_file_path_for_target, xtream_get_storage_path, BPlusTree};
    use shared::model::EpgChannel;

    const HEALTHY: &str = "f1.calendar";
    const UNREADABLE: &str = "a.unreadable";
    let t = chrono::Utc::now().timestamp() - 7200;
    let dir = tempfile::tempdir().unwrap();
    let (app, target, vid) =
        publish_with(dir.path(), &[(t, t + 1800, "movie/1356670")], |target, [live, _, other], _, _| {
            target.options.as_mut().unwrap().epg_output.vod_catchup.insert(UNREADABLE.into(), 7u16.try_into().unwrap());
            *other = live.clone();
            other.provider_id = 101;
            other.url = "http://example.invalid/other.ts".into();
            other.epg_channel_id = Some(UNREADABLE.into());
        })
        .await;
    {
        let storage = xtream_get_storage_path(&app.app_config.config.load(), &target.name).unwrap();
        let path = xtream_get_epg_file_path_for_target(&storage);
        let _guard = app.app_config.file_locks.write_lock(&path).await;
        let key: Arc<str> = HEALTHY.into();
        let guide = BPlusTree::<Arc<str>, EpgChannel>::load(&path).unwrap();
        let row = serde_json::to_value(guide.query(&key).unwrap()).unwrap();
        let mut mixed = BPlusTree::<Arc<str>, serde_json::Value>::new();
        mixed.insert(key, row);
        mixed.insert(UNREADABLE.into(), serde_json::Value::Bool(false));
        mixed.store_with_index(&path, |_| 0u64).unwrap();
    }

    let router = router(app, &target, None, None);
    let live = streams(&router, "live").await;
    assert_eq!(live.len(), 2);
    for (key, days) in [(HEALTHY, 7), (UNREADABLE, 0)] {
        let row = live.iter().find(|row| row["epg_channel_id"] == key).unwrap();
        assert_eq!(row["tv_archive_duration"], days, "{key}");
    }
    let row = &table(&router, &vid).await.epg_listings[0];
    assert_eq!(row.has_archive, Some(1));
    assert_eq!(row.start_timestamp, t.to_string());
    assert_replay(&router, &vid, &row.start_timestamp, Some("feature")).await;
}

#[tokio::test]
async fn vod_catchup_all_skip_live_hides_replay_but_keeps_the_movie() {
    let t = chrono::Utc::now().timestamp() - 7200;
    for memory in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (app, target, vid) = publish_with(dir.path(), &[(t, t + 1800, "movie/1356670")], |target, _, _, _| {
            target.use_memory_cache = memory;
        })
        .await;
        let original = app.app_config.sources.load_full();
        let router = router(app.clone(), &target, None, None);
        for skip in [false, true, false] {
            let mut sources = (*original).clone();
            if skip {
                for input in &mut sources.inputs {
                    Arc::make_mut(input).options = Some(ConfigInputOptions {
                        flags: ConfigInputFlags::SkipLive.into(),
                        ..ConfigInputOptions::defaults().clone()
                    });
                }
            }
            app.app_config.sources.store(Arc::new(sources));
            assert_eq!(streams(&router, "vod").await.len(), 2);
            let listing = streams(&router, "live").await;
            if skip {
                assert_eq!(listing, Vec::<serde_json::Value>::new());
                let (status, body) = get(
                    &router,
                    &format!(
                        "/player_api.php?username=alice&password=pass&action=get_simple_data_table&stream_id={vid}"
                    ),
                )
                .await;
                assert_eq!(status, StatusCode::OK);
                assert_eq!(serde_json::from_str::<serde_json::Value>(&body).unwrap(), serde_json::json!([]));
            } else {
                assert_eq!(listing[0]["tv_archive_duration"], 7);
                assert_eq!(table(&router, &vid).await.epg_listings[0].has_archive, Some(1));
            }
            assert_eq!(xmltv(&router).await.contains(&format!("catchup-id=\"{t}\"")), !skip);
            assert_replay(&router, &vid, &t.to_string(), (!skip).then_some("feature")).await;
        }
    }
}

#[tokio::test]
async fn vod_catchup_preserves_distinct_playlist_and_guide_spellings() {
    let now = chrono::Utc::now().timestamp();
    let t = now - 7200;
    let dir = tempfile::tempdir().unwrap();
    let (app, target, vid) = publish_with(
        dir.path(),
        &[(t, t + 1800, "movie/1356670"), (now - 60, now + 1800, "")],
        |target, [live, _, _], _, guide| {
            let output = &mut target.options.as_mut().unwrap().epg_output;
            output.adopt_guide_id_case = false;
            output.vod_catchup.clear();
            output.vod_catchup.insert("Festival.Mix".into(), 7u16.try_into().unwrap());
            live.epg_channel_id = Some("festival.mix".into());
            guide.id = "Festival.Mix".into();
        },
    )
    .await;
    let router = router(app, &target, None, None);
    let live = &streams(&router, "live").await[0];
    assert_eq!(live["epg_channel_id"], "festival.mix");
    assert_eq!(live["tv_archive_duration"], 7);
    let rows = table(&router, &vid).await.epg_listings;
    assert_eq!(rows[0].has_archive, Some(1));
    assert_eq!(rows[0].channel_id.as_ref(), "festival.mix");
    let (status, body) =
        get(&router, &format!("/player_api.php?username=alice&password=pass&action=get_short_epg&stream_id={vid}"))
            .await;
    assert_eq!(status, StatusCode::OK);
    let short: ShortEpgResultDto = serde_json::from_str(&body).unwrap();
    assert_eq!(short.epg_listings[0].channel_id.as_ref(), "festival.mix");
    let xml = xmltv(&router).await;
    assert!(xml.contains("<channel id=\"Festival.Mix\""));
    assert!(xml.contains("channel=\"Festival.Mix\""));
    assert!(xml.contains(&format!("catchup-id=\"{t}\"")));
    assert_replay(&router, &vid, &t.to_string(), Some("feature")).await;
}

#[tokio::test]
async fn retained_movies_follow_current_inputs_even_without_vod_catchup() {
    for memory in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (app, target, _) = publish_with(dir.path(), &[], |target, _, _, _| {
            target.options.as_mut().unwrap().epg_output.vod_catchup.clear();
            target.use_memory_cache = memory;
        })
        .await;
        let original = app.app_config.sources.load_full();
        let router = router(app.clone(), &target, None, None);
        let movies = streams(&router, "vod").await;
        let vid = movies.iter().find(|m| m["tmdb"] == "1356670").unwrap()["stream_id"].as_u64().unwrap();
        let movie = format!("/movie/alice/pass/{vid}");
        let info = format!("/player_api.php?username=alice&password=pass&action=get_vod_info&vod_id={vid}");
        for enabled in [true, false, true] {
            let mut config = (*original).clone();
            Arc::make_mut(&mut config.inputs[1]).enabled = enabled;
            app.app_config.sources.store(Arc::new(config));
            assert_vod_categories_match_streams(&router, if enabled { 2 } else { 0 }).await;
            let (status, body) = get(&router, &info).await;
            assert_eq!(status, StatusCode::OK);
            let doc: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(doc["movie_data"]["stream_id"].as_u64(), enabled.then_some(vid));
            let (status, body) = get(&router, &movie).await;
            if enabled {
                assert_eq!(status, StatusCode::PARTIAL_CONTENT);
                assert_eq!(body, "feature");
            } else {
                assert_eq!(status, StatusCode::NOT_FOUND);
            }
        }
    }
}
