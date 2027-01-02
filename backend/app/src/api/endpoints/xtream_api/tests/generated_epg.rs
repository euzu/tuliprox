use super::*;
use tuliprox_core::model::{GeneratedChannel, GeneratedGuide, GuidePlan, GuideWindow};

const DAY_SECONDS: i64 = 86_400;
const GUIDE_ID: &str = "tp-gen.0123456789abcdef";

/// A target whose guide is one generated channel with a block per day: yesterday, today and tomorrow.
async fn generated_guide_state(dir: &tempfile::TempDir, now: i64) -> (Arc<AppState>, Arc<ConfigTarget>) {
    let mut generated = GeneratedGuide::default();
    assert!(generated.insert(GeneratedChannel {
        id: GUIDE_ID.intern(),
        title: Some("Formula 1".intern()),
        icon: None,
        plan: GuidePlan::Blocks { title: "Round the clock".intern(), desc: Some("All day".intern()), block_hours: 24 },
        window: Arc::new(GuideWindow { timezone: "UTC".parse().expect("timezone"), days_past: 1, days_future: 1, now }),
    }));

    let config = Config { storage_dir: dir.path().to_string_lossy().into_owned(), ..Config::default() };
    let target = Arc::new(short_epg_target());
    let xtream_storage = xtream_get_storage_path(&config, &target.name).expect("xtream storage path");
    std::fs::create_dir_all(&xtream_storage).expect("create xtream storage");
    epg_write_file(
        &target.name,
        &Epg { generated: Arc::new(generated), ..Default::default() },
        &xtream_get_epg_file_path_for_target(&xtream_storage),
        &std::collections::HashMap::<Arc<str>, Arc<str>>::new(),
        None,
        &shared::model::EpgOutputOptions::default(),
    )
    .expect("write target EPG");

    let mut input = m3u_timeshift_input();
    input.input_type = InputType::Xtream;
    // A provider request would fail the call.
    input.url = "http://127.0.0.1:9".to_string();
    let mut item = m3u_catchup_item("Formula 1", &input.name, "channel/index.m3u8", None);
    item.epg_channel_id = Some(GUIDE_ID.intern());
    let app_state = create_test_app_state(config);
    cache_xtream_test_item(&app_state, &target, item, Some(input)).await;
    (app_state, target)
}

/// Title, start, stop, `now_playing` and `has_archive` of every listing.
async fn listings(response: axum::response::Response) -> Vec<(String, i64, i64, Option<u64>, Option<u64>)> {
    let body = response_body_text(response).await.expect("body");
    let json: serde_json::Value = serde_json::from_str(&body).expect("json");
    json["epg_listings"]
        .as_array()
        .expect("epg listings")
        .iter()
        .map(|entry| {
            assert_eq!(entry["channel_id"], GUIDE_ID);
            let title = BASE64_STANDARD.decode(entry["title"].as_str().expect("title")).expect("base64 title");
            let timestamp =
                |field: &str| entry[field].as_str().and_then(|value| value.parse().ok()).expect("timestamp");
            (
                String::from_utf8(title).expect("title is UTF-8"),
                timestamp("start_timestamp"),
                timestamp("stop_timestamp"),
                entry["now_playing"].as_u64(),
                entry["has_archive"].as_u64(),
            )
        })
        .collect()
}

#[tokio::test]
async fn short_epg_and_data_table_list_generated_programmes() {
    let dir = tempdir().expect("temp dir");
    let now = chrono::Utc::now().timestamp();
    let today = now - now.rem_euclid(DAY_SECONDS);
    let (app_state, target) = generated_guide_state(&dir, now).await;
    let mut user = ProxyUserCredentials::default();
    user.output_clusters = ClusterFlags::all();
    let block = |day: i64, now_playing, has_archive| {
        let start = today + day * DAY_SECONDS;
        ("Round the clock".to_string(), start, start + DAY_SECONDS, now_playing, has_archive)
    };

    let short = xtream_get_short_epg(&app_state, &user, &target, "100", 4, "").await.into_response();
    assert_eq!(listings(short).await, [block(0, None, Some(1)), block(1, None, Some(1))]);

    let table = xtream_get_catchup_response(&app_state, &user, &target, "100", "", "", 0).await.into_response();
    assert_eq!(
        listings(table).await,
        [block(-1, Some(0), Some(1)), block(0, Some(1), Some(0)), block(1, Some(0), Some(0))]
    );
}
