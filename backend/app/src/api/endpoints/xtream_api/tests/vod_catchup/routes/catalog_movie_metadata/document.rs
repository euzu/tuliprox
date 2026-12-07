use super::{add_viewer_with_vod_bouquet, guide_xml, Fixture, Row};
use crate::{
    api::{
        endpoints::xtream_api::tests::{
            create_test_vod_item, short_epg_live_item, short_epg_target, vod_catchup::publish_lineup,
        },
        model::create_test_app_state,
    },
    model::{Config, ConfigInput, M3uTargetOutput, TargetOutput},
};
use serde::Deserialize;
use shared::model::{EpgChannel, EpgEpisodeNum, EpgProgramme, InputType, PlaylistItemType, StreamProperties};
use std::sync::Arc;

const TCM: &str = "tcm-usa.test";
const CINE: &str = "cine-plus-festival.test";

async fn two_channels(start: i64) -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let app = create_test_app_state(Config {
        storage_dir: dir.path().to_str().unwrap().into(),
        user_config_dir: Some(dir.path().join("users").to_str().unwrap().into()),
        ..Default::default()
    });
    let mut target = short_epg_target();
    target.output.push(TargetOutput::M3u(M3uTargetOutput::default()));
    let channels = &mut target.options.get_or_insert_with(Default::default).epg_output.catalog_movie_metadata;
    let mut items = Vec::new();
    let mut guide = Vec::new();
    for (id, name, tmdb, hour, broadcast, edition, original) in [
        (TCM, "TCM USA", 751, 0, "Murder at the Gallop", "Después del funeral", Some("Murder at the Gallop")),
        (CINE, "Ciné+ Festival", 562_299, 1, "Eva en août", "La virgen de agosto", None),
    ] {
        channels.insert(id.into());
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
        let Some(StreamProperties::Video(video)) = &mut movie.additional_properties else { panic!("expected a movie") };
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
    let target = Arc::new(target);
    let vid = publish_lineup(&app, &target, inputs.into(), items, guide).await;
    Fixture::from_parts(dir, app, target, vid)
}

// Keep the order of the children of <tv>; separate Vecs for channel and programme would lose it.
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

impl Document {
    fn layout(&self) -> Vec<(&str, &str)> {
        self.entries
            .iter()
            .map(|entry| match entry {
                Entry::Channel { id } => ("channel", id.as_str()),
                Entry::Programme(row) => ("programme", row.channel.as_str()),
            })
            .collect()
    }

    fn programmes(&self) -> impl Iterator<Item = &Row> {
        self.entries.iter().filter_map(|entry| match entry {
            Entry::Programme(row) => Some(row.as_ref()),
            Entry::Channel { .. } => None,
        })
    }
}

#[tokio::test]
async fn catalog_movie_metadata_writes_all_visible_channels_before_the_first_programme() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = two_channels(t).await;
    add_viewer_with_vod_bouquet(&fix, "bob", "[]");
    let stamp =
        |seconds| chrono::DateTime::from_timestamp(seconds, 0).unwrap().format("%Y%m%d%H%M%S +0000").to_string();
    for (viewer, titles) in [
        ("alice", [vec!["Después del funeral", "Murder at the Gallop"], vec!["La virgen de agosto"]]),
        ("bob", [vec!["Murder at the Gallop"], vec!["Eva en août"]]),
    ] {
        let doc: Document = quick_xml::de::from_str(&guide_xml(&fix, viewer, "xtream").await).unwrap();
        assert_eq!(
            doc.layout(),
            [("channel", TCM), ("channel", CINE), ("programme", TCM), ("programme", CINE)],
            "{viewer}"
        );
        for (row, (titles, start)) in doc.programmes().zip(titles.into_iter().zip([t, t + 3600])) {
            assert_eq!(row.title, titles);
            assert_eq!((&row.start, &row.stop), (&stamp(start), &stamp(start + 3600)));
            assert_eq!((row.live, row.archive.as_ref()), (None, None));
        }
    }
    fix.bouquet("live", "Ciné+ Festival");
    let doc: Document = quick_xml::de::from_str(&guide_xml(&fix, "alice", "xtream").await).unwrap();
    assert_eq!(doc.layout(), [("channel", CINE), ("programme", CINE)]);
}

#[tokio::test]
async fn catalog_movie_metadata_leaves_the_m3u_and_opted_out_xmltv_layout_alone() {
    let fix = two_channels(chrono::Utc::now().timestamp() + 86_400).await;
    let m3u = guide_xml(&fix, "alice", "m3u").await;
    let doc: Document = quick_xml::de::from_str(&m3u).unwrap();
    assert_eq!(doc.layout(), [("channel", TCM), ("channel", CINE), ("programme", TCM), ("programme", CINE)]);
    fix.mutate_sources(|s| {
        Arc::make_mut(&mut s.sources[0].targets[0]).options.as_mut().unwrap().epg_output.catalog_movie_metadata.clear();
    });
    assert_eq!(guide_xml(&fix, "alice", "xtream").await, m3u);
    assert_eq!(guide_xml(&fix, "alice", "m3u").await, m3u);

    // Replay alone does not change the guide for these future airings.
    fix.mutate_sources(|s| {
        let options = Arc::make_mut(&mut s.sources[0].targets[0]).options.as_mut().unwrap();
        options.epg_output.vod_catchup.insert(TCM.into(), std::num::NonZeroU16::new(7).unwrap());
    });
    assert_eq!(guide_xml(&fix, "alice", "xtream").await, m3u);
}
