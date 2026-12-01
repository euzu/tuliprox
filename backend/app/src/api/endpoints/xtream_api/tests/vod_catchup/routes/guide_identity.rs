use super::{assert_replay, get, router, streams, table, Router, StatusCode};
use crate::{
    api::model::create_test_app_state,
    library::{resolve_metadata_storage_path, MediaMetadata, MetadataCacheEntry, MetadataStorage, MovieMetadata},
    model::{
        Config, ConfigInput, ConfigSource, EpgConfig, EpgSource, LibraryConfig, LibraryScanDirectory, M3uTargetOutput,
        SourcesConfig, TargetOutput,
    },
    processing::processor::{exec_processing, ProcessingRun},
};
use shared::model::{EpgSourceDto, InputType, LibraryConfigDto, NoopSink};
use std::{path::Path, sync::Arc};

const MIXED: &str = "Festival.Mix";
const LOWER: &str = "festival.mix";

fn live_input(root: &Path, id: u16, spelling: &str, start: i64) -> ConfigInput {
    let name = format!("Feed {id}");
    let playlist = root.join(format!("{id}.m3u"));
    let guide = root.join(format!("{id}.xml"));
    let stamp = |t| chrono::DateTime::from_timestamp(t, 0).unwrap().format("%Y%m%d%H%M%S +0000").to_string();
    std::fs::write(
        &playlist,
        format!("#EXTM3U\n#EXTINF:-1 tvg-id=\"{spelling}\" group-title=\"Live\",{name}\nhttp://127.0.0.1:1/{id}.ts\n"),
    )
    .unwrap();
    std::fs::write(
        &guide,
        format!(
            r#"<tv><channel id="{spelling}"><display-name>{name}</display-name></channel>
<programme channel="{spelling}" start="{}" stop="{}"><title>Film {id}</title>
<episode-num system="themoviedb.org">movie/1356670</episode-num></programme></tv>"#,
            stamp(start),
            stamp(start + 300)
        ),
    )
    .unwrap();
    ConfigInput {
        id,
        name: name.into(),
        url: playlist.to_str().unwrap().into(),
        epg: Some(EpgConfig {
            sources: vec![EpgSource::from(&EpgSourceDto { url: guide.to_str().unwrap().into(), ..Default::default() })],
            smart_match: None,
            configured_sources: None,
        }),
        input_type: InputType::M3u,
        enabled: true,
        ..Default::default()
    }
}

/// Start at acquisition, not at `persist_playlist`: each input adopts its own guide's spelling first.
async fn process_inputs(root: &Path, starts: [i64; 2], disk: bool, adopt: bool, lowercase: bool) -> Router {
    let storage = root.to_str().unwrap();
    let file = root.join("film.mp4");
    std::fs::write(&file, b"the feature").unwrap();
    let movie =
        MediaMetadata::Movie(MovieMetadata { title: "Film".into(), tmdb_id: Some(1_356_670), ..Default::default() });
    MetadataStorage::new(resolve_metadata_storage_path(None, storage))
        .store(&MetadataCacheEntry::new(file.to_str().unwrap().into(), 11, 0, movie))
        .await
        .unwrap();
    let mut library = LibraryConfig::from(&LibraryConfigDto { enabled: true, ..Default::default() });
    library.scan_directories.push(LibraryScanDirectory { path: storage.into(), enabled: true, ..Default::default() });
    let app = create_test_app_state(Config {
        storage_dir: storage.into(),
        library: Some(library),
        disk_based_processing: disk,
        ..Default::default()
    });
    let inputs = vec![
        Arc::new(live_input(root, 1, MIXED, starts[0])),
        Arc::new(live_input(root, 2, LOWER, starts[1])),
        Arc::new(ConfigInput {
            id: 3,
            name: "films".into(),
            input_type: InputType::Library,
            enabled: true,
            ..Default::default()
        }),
    ];
    let mut target = super::super::short_epg_target();
    target.use_memory_cache = !disk;
    target.output.push(TargetOutput::M3u(M3uTargetOutput {
        filename: Some(root.join("published.m3u").to_str().unwrap().into()),
        ..Default::default()
    }));
    let options = &mut target.options.get_or_insert_with(Default::default).epg_output;
    options.adopt_guide_id_case = adopt;
    options.lowercase_ids = lowercase;
    options.vod_catchup.insert(if lowercase { LOWER } else { MIXED }.into(), 7u16.try_into().unwrap());
    let target = Arc::new(target);
    let sources = SourcesConfig {
        sources: vec![ConfigSource {
            inputs: inputs.iter().map(|i| i.name.clone()).collect(),
            targets: vec![target.clone()],
        }],
        inputs,
        ..Default::default()
    };
    let selected = sources.validate_targets(None).unwrap();
    app.app_config.sources.store(Arc::new(sources));
    exec_processing(
        ProcessingRun::new(reqwest::Client::new(), app.app_config.clone(), Arc::new(selected), NoopSink)
            .with_playlist_state(app.playlists.clone()),
    )
    .await;
    router(app, &target, None, None)
}

#[derive(serde::Deserialize)]
struct Guide {
    channel: Vec<Channel>,
    programme: Vec<Airing>,
}
#[derive(serde::Deserialize)]
struct Channel {
    #[serde(rename = "@id")]
    id: String,
}
#[derive(serde::Deserialize)]
struct Airing {
    #[serde(rename = "@channel")]
    channel: String,
    #[serde(rename = "@catchup-id")]
    start: String,
}

#[tokio::test]
async fn vod_catchup_two_inputs_follow_the_published_guide_id() {
    let t = chrono::Utc::now().timestamp() - 7200;
    let starts = [t, t + 900];
    for disk in [false, true] {
        for (adopt, lowercase, published, playlist_ids) in [
            (true, false, MIXED, [MIXED, MIXED]),
            (false, false, MIXED, [MIXED, LOWER]),
            (true, true, LOWER, [LOWER, LOWER]),
            (false, true, LOWER, [LOWER, LOWER]),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let router = process_inputs(dir.path(), starts, disk, adopt, lowercase).await;
            let (status, xml) = get(&router, "/xmltv.php?username=alice&password=pass").await;
            assert_eq!(status, StatusCode::OK);
            let guide: Guide = quick_xml::de::from_str(&xml).unwrap();
            assert_eq!(guide.channel.len(), 1);
            assert_eq!(guide.channel[0].id, published);
            assert_eq!(guide.programme.len(), 2);
            for (p, start) in guide.programme.iter().zip(starts) {
                assert_eq!(p.channel, published);
                assert_eq!(p.start, start.to_string());
            }
            let mut live = streams(&router, "live").await;
            live.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
            assert_eq!(live.len(), 2);
            assert_ne!(live[0]["stream_id"], live[1]["stream_id"]);
            let m3u = std::fs::read_to_string(dir.path().join("published.m3u")).unwrap();
            for ((item, name), id) in live.iter().zip(["Feed 1", "Feed 2"]).zip(playlist_ids) {
                assert_eq!(item["name"], name);
                assert_eq!(item["tv_archive_duration"], 7, "{name}: disk={disk}, adopt={adopt}, lowercase={lowercase}");
                assert_eq!(item["tv_archive"], 1);
                assert_eq!(item["epg_channel_id"], id);
                assert!(m3u
                    .lines()
                    .any(|line| line.ends_with(&format!(",{name}")) && line.contains(&format!("tvg-id=\"{id}\""))));
                let vid = item["stream_id"].as_u64().unwrap().to_string();
                let rows = table(&router, &vid).await.epg_listings;
                assert_eq!(rows.len(), 2);
                for (row, airing) in rows.iter().zip(&guide.programme) {
                    assert_eq!(row.channel_id.as_ref(), id);
                    assert_eq!(row.start_timestamp, airing.start);
                    assert_eq!(row.has_archive, Some(1));
                    assert_replay(&router, &vid, &airing.start, Some("feature")).await;
                }
            }
        }
    }
}
