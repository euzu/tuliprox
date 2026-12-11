use super::{
    add_viewer_without_matching_vod, assert_alias_guide, guide_during_refresh, guide_xml, movie_properties,
    restrict_to_live, Fixture, Row, XMLTV,
};
use crate::{
    api::{
        endpoints::xtream_api::tests::{
            create_test_vod_item, short_epg_live_item, short_epg_target, vod_catchup::publish_lineup,
        },
        model::{create_test_app_state, AppState},
    },
    model::{Config, ConfigInput, ConfigTarget, M3uTargetOutput, TargetOutput},
};
use serde::Deserialize;
use shared::model::{CatalogMovieMetadataScope, EpgChannel, EpgEpisodeNum, EpgProgramme, InputType, PlaylistItemType};
use std::sync::Arc;

const TCM: &str = "tcm-usa.test";
const CINE: &str = "cine-plus-festival.test";

async fn two_channels(start: i64) -> Fixture { with_channels(start, &format!("[{TCM}, {CINE}]"), &[TCM, CINE]).await }

async fn with_channels(start: i64, metadata: &str, ids: &[&str]) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let app = create_test_app_state(Config {
        storage_dir: dir.path().to_str().unwrap().into(),
        user_config_dir: Some(dir.path().join("users").to_str().unwrap().into()),
        ..Default::default()
    });
    let mut target = short_epg_target();
    target.output.push(TargetOutput::M3u(M3uTargetOutput::default()));
    target.options =
        Some(serde_saphyr::from_str(&format!("epg_output:\n  catalog_movie_metadata: {metadata}")).unwrap());
    let target = Arc::new(target);
    let vid = publish_channels(&app, &target, start, ids).await;
    Fixture::from_parts(dir, app, target, vid)
}

async fn publish_channels(app: &AppState, target: &Arc<ConfigTarget>, start: i64, ids: &[&str]) -> String {
    let mut items = Vec::new();
    let mut guide = Vec::new();
    for (id, name, tmdb, hour, broadcast, edition, original) in [
        (TCM, "TCM USA", 751, 0, "Murder at the Gallop", "Después del funeral", Some("Murder at the Gallop")),
        (CINE, "Ciné+ Festival", 562_299, 1, "Eva en août", "La virgen de agosto", None),
    ] {
        if !ids.contains(&id) {
            continue;
        }
        let mut live = short_epg_live_item();
        live.provider_id = hour + 1;
        live.input_stream_id = live.provider_id.to_string().into();
        live.name = name.into();
        live.group = name.into();
        live.epg_channel_id = Some(id.into());
        live.url = format!("http://example.invalid/{id}.ts").into();
        items.push(live);

        let mut movie =
            create_test_vod_item(&format!("http://example.invalid/{tmdb}.mp4"), "mp4", PlaylistItemType::Video);
        movie.provider_id = tmdb;
        movie.input_stream_id = tmdb.to_string().into();
        movie.title = edition.into();
        movie.group = "Movies".into();
        let video = movie_properties(&mut movie);
        video.tmdb = Some(tmdb);
        video.details.get_or_insert_with(Default::default).o_name = original.map(Into::into);
        items.push(movie);

        let start = start + i64::from(hour) * 3600;
        let mut channel = EpgChannel::new(id.into());
        let mut airing = EpgProgramme::new_all(start, start + 3600, id.into(), Some(broadcast.into()), None, None);
        airing
            .episode_nums
            .push(EpgEpisodeNum { system: Some("themoviedb.org".into()), value: format!("movie/{tmdb}").into() });
        channel.programmes.push(airing);
        guide.push(Arc::new(channel));
    }
    let inputs = [("local", InputType::M3u), ("strong", InputType::Xtream)].map(|(name, input_type)| ConfigInput {
        name: name.into(),
        input_type,
        enabled: true,
        ..Default::default()
    });
    publish_lineup(app, target, inputs.into(), &items, guide).await
}

#[derive(Deserialize)]
struct Document {
    #[serde(rename = "$value", default)]
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum Entry {
    Channel {
        #[serde(rename = "@id")]
        id: String,
    },
    Programme(Box<Row>),
}

async fn assert_airings(fix: &Fixture, viewer: &str, output: &str, expected: &[(&str, i64, &[&str])]) {
    let doc: Document = quick_xml::de::from_str(&guide_xml(fix, viewer, output).await).unwrap();
    let stamp = |t| chrono::DateTime::from_timestamp(t, 0).unwrap().format("%Y%m%d%H%M%S +0000").to_string();
    assert_eq!(doc.entries.len(), 2 * expected.len(), "one declaration and one airing per visible channel");
    for &(channel, start, titles) in expected {
        assert!(doc.entries.iter().any(|e| matches!(e, Entry::Channel { id } if id == channel)));
        let row = doc
            .entries
            .iter()
            .find_map(|e| match e {
                Entry::Programme(row) if row.channel == channel => Some(row),
                _ => None,
            })
            .expect("visible airing");
        assert_eq!(row.title, titles, "{viewer} {channel}");
        assert_eq!((&row.start, &row.stop), (&stamp(start), &stamp(start + 3600)));
        assert_eq!((row.live, row.archive.as_ref()), (None, None));
    }
}

#[tokio::test]
async fn catalog_movie_metadata_shows_both_films_from_the_viewers_editions() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = two_channels(t).await;
    add_viewer_without_matching_vod(&fix, "bob");
    let festival = (CINE, t + 3600, &["La virgen de agosto"][..]);
    assert_airings(&fix, "alice", "xtream", &[(TCM, t, &["Después del funeral", "Murder at the Gallop"]), festival])
        .await;
    assert_airings(&fix, "bob", "xtream", &[(TCM, t, &["Murder at the Gallop"]), (CINE, t + 3600, &["Eva en août"])])
        .await;
    fix.bouquet("live", "Ciné+ Festival");
    assert_airings(&fix, "alice", "xtream", &[festival]).await;
}

#[tokio::test]
async fn catalog_movie_metadata_all_includes_a_channel_added_on_the_next_refresh() {
    let t = chrono::Utc::now().timestamp() - 3 * 3600;
    let fix = with_channels(t, "all", &[TCM]).await;
    let tcm = (TCM, t, &["Después del funeral", "Murder at the Gallop"][..]);
    assert_airings(&fix, "alice", "xtream", &[tcm]).await;

    add_viewer_without_matching_vod(&fix, "bob");
    publish_channels(&fix.app, &fix.target, t, &[TCM, CINE]).await;
    let broadcast = [(TCM, t, &["Murder at the Gallop"][..]), (CINE, t + 3600, &["Eva en août"][..])];
    let reads = fix.app.playlists.observe_video_batches();
    assert_airings(&fix, "alice", "xtream", &[tcm, (CINE, t + 3600, &["La virgen de agosto"])]).await;
    assert_eq!(reads.try_iter().map(|(_, ids)| ids.len()).collect::<Vec<_>>(), [2], "one batch across both channels");
    assert_airings(&fix, "bob", "xtream", &broadcast).await;
    assert_airings(&fix, "alice", "m3u", &broadcast).await;
    fix.bouquet("live", "TCM USA");
    assert_airings(&fix, "alice", "xtream", &[tcm]).await;
}

#[tokio::test]
async fn catalog_movie_metadata_all_uses_only_filtered_live_channels_for_xtream() {
    use crate::repository::{xtream_get_file_path, xtream_get_storage_path};
    use shared::model::XtreamCluster;

    let t = chrono::Utc::now().timestamp() + 86_400;
    let mut fix = with_channels(t, "all", &[TCM, CINE]).await;
    fix.set_router(None, None, Some(r#"Group = "TCM USA""#));
    restrict_to_live(&fix);
    let expected = Some((TCM, "Murder at the Gallop", None));
    let storage = xtream_get_storage_path(&fix.app.app_config.config.load(), &fix.target.name).unwrap();
    let video = xtream_get_file_path(&storage, XtreamCluster::Video);
    assert!(video.is_file());
    {
        let _writer = fix.app.app_config.file_locks.write_lock(&video).await;
        for use_memory_cache in [true, false] {
            fix.mutate_sources(|s| Arc::make_mut(&mut s.sources[0].targets[0]).use_memory_cache = use_memory_cache);
            let view = tokio::time::timeout(std::time::Duration::from_secs(5), fix.guide_at(XMLTV))
                .await
                .expect("a filtered Live-only viewer must not wait for Video");
            assert_alias_guide(&view, expected);
        }
    }

    // Without a selector an M3U-first mixed target filters its M3U guide using the Xtream listing.
    fix.mutate_sources(|s| Arc::make_mut(&mut s.sources[0].targets[0]).output.reverse());
    for uri in ["/xmltv.php?username=alice&password=pass", "/xmltv.php?username=alice&password=pass&output=m3u"] {
        assert_alias_guide(&fix.guide_at(uri).await, expected);
    }
    // CINE is outside the selection, so only the ordinary content filter can exclude it here.
    fix.mutate_sources(|s| {
        Arc::make_mut(&mut s.sources[0].targets[0]).options.as_mut().unwrap().epg_output.catalog_movie_metadata =
            [TCM].into();
    });
    assert_alias_guide(&fix.guide_at(XMLTV).await, expected);
}

#[tokio::test]
async fn catalog_movie_metadata_all_applies_the_content_filter_to_the_refreshed_live_listing() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let mut fix = with_channels(t, "all", &[TCM]).await;
    fix.set_router(None, None, Some(r#"Group != "TCM USA""#));
    let view = guide_during_refresh(&fix, async {
        publish_channels(&fix.app, &fix.target, t, &[TCM, CINE]).await;
    })
    .await;
    assert_alias_guide(&view, Some((CINE, "La virgen de agosto", None)));
}

#[tokio::test]
async fn catalog_movie_metadata_keeps_the_broadcaster_titles_on_m3u_and_opted_out_xtream() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = two_channels(t).await;
    let broadcast = [(TCM, t, &["Murder at the Gallop"][..]), (CINE, t + 3600, &["Eva en août"][..])];
    assert_airings(&fix, "alice", "m3u", &broadcast).await;
    fix.mutate_sources(|s| {
        let options = &mut Arc::make_mut(&mut s.sources[0].targets[0]).options.as_mut().unwrap().epg_output;
        options.catalog_movie_metadata = CatalogMovieMetadataScope::default();
        options.vod_catchup.insert(TCM.into(), std::num::NonZeroU16::new(7).unwrap());
    });
    assert_airings(&fix, "alice", "xtream", &broadcast).await;
}
