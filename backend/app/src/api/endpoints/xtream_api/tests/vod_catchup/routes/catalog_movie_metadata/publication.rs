use super::{
    guide_during_refresh, playlist_groups, publish_guide_ids, published_channel, republish, Epg, Fixture,
    PlaylistGroup, XMLTV,
};
use crate::{
    model::{M3uTargetOutput, TargetOutput},
    repository::{
        ReplayListingStage, BEFORE_XMLTV_DOCUMENT_LOCK, REPLAY_LISTING_PAUSE, XMLTV_ATTEMPT_COUNT,
        XMLTV_DOCUMENT_LOCK_PAUSE_ATTEMPTS,
    },
};
use shared::model::CatalogMovieMetadataScope;
use std::{
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::Barrier;

const M3U_GUIDE: &str = "/xmltv.php?username=alice&password=pass&output=m3u";

// The new Live row uses a different guide ID and archive window. Both schedules stay in the EPG,
// and an ID carried only by Video supplies a third, unenriched broadcaster listing.
async fn changing_listing(memory: bool) -> (Fixture, Vec<PlaylistGroup>, Epg) {
    let t = chrono::Utc::now().timestamp() - 7200;
    let mut groups = Vec::new();
    let mut fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, items, _, channel| {
        target.use_memory_cache = memory;
        let options = &mut target.options.as_mut().unwrap().epg_output;
        options.catalog_movie_metadata = ["old", "festival"].into();
        options.vod_catchup =
            [("old".into(), 3u16.try_into().unwrap()), ("festival".into(), 7u16.try_into().unwrap())].into();
        items[0].epg_channel_id = Some("old".into());
        items[1].epg_channel_id = Some("schedule".into());
        items[1].title = "Catalogue film".into();
        channel.id = "old".into();
        groups = playlist_groups(items);
    })
    .await;
    fix.set_router(None, None, Some(r#"Group != "Hidden""#));
    let old = published_channel(&fix, "old").await;
    let children = ["old", "festival", "schedule"].map(|id| {
        let mut channel = old.clone();
        channel.id = id.into();
        channel.programmes[0].title = Some("Broadcaster film".into());
        Arc::new(channel)
    });
    groups[0].channels[0].header.epg_channel_id = Some("festival".into());
    (fix, groups, Epg { children: children.into(), ..Default::default() })
}

#[tokio::test]
async fn a_filtered_viewer_keeps_the_document_when_a_guide_changes_on_every_xmltv_attempt() {
    let t = chrono::Utc::now().timestamp() - 7200;
    let mut fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, _, _, _| {
        let options = &mut target.options.as_mut().unwrap().epg_output;
        options.vod_catchup.clear();
        options.catalog_movie_metadata = CatalogMovieMetadataScope::default();
    })
    .await;
    fix.set_router(None, None, Some(r#"Group = "Sports""#));
    let template = published_channel(&fix, "f1.calendar").await;

    let barrier = Arc::new(Barrier::new(2));
    let attempts = Arc::new(AtomicUsize::new(0));
    let request_attempts = Arc::clone(&attempts);
    let request = BEFORE_XMLTV_DOCUMENT_LOCK.scope(Arc::clone(&barrier), async {
        XMLTV_ATTEMPT_COUNT
            .scope(request_attempts, XMLTV_DOCUMENT_LOCK_PAUSE_ATTEMPTS.scope(3, fix.guide_at(XMLTV)))
            .await
    });
    let publish = async {
        for version in 1..=3 {
            barrier.wait().await;
            let mut channel = template.clone();
            channel.programmes[0].title = Some(format!("Version {version}").into());
            publish_guide_ids(&fix, &channel, &["f1.calendar"]).await;
            barrier.wait().await;
        }
    };
    let view = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(request, publish).0 })
        .await
        .expect("XMLTV and the guide publisher must both make progress");
    assert_eq!(view.channel.len(), 1);
    assert_eq!(view.channel[0].id, "f1.calendar");
    assert_eq!(view.programme.len(), 1);
    assert_eq!(view.programme[0].channel, "f1.calendar");
    assert_eq!(view.programme[0].title, "Version 3");
    assert_eq!(attempts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn a_filtered_m3u_viewer_serves_the_guide_of_the_publication_its_filter_saw() {
    let t = chrono::Utc::now().timestamp() - 7200;
    let mut groups = Vec::new();
    let mut fix = Fixture::with_config(&[(t, t + 1800, "movie/1356670")], |target, items, _, _| {
        target.output.insert(0, TargetOutput::M3u(M3uTargetOutput::default()));
        items[0].epg_channel_id = Some("old".into());
        items[0].group = "Selected".into();
        groups = playlist_groups(items);
    })
    .await;
    fix.set_router(None, None, Some(r#"Group = "Selected""#));
    let template = published_channel(&fix, "f1.calendar").await;
    let children = ["old", "festival"].map(|id| {
        let mut channel = template.clone();
        channel.id = id.into();
        channel.programmes[0].title = Some(format!("{id} airing").into());
        Arc::new(channel)
    });
    let epg = Epg { children: children.into(), ..Default::default() };
    // Publish both channels up front. The later refresh keeps this EPG.
    republish(&fix, &mut groups, Some(&epg)).await;

    // The refresh moves the selected row to the other guide ID right before the guide is locked.
    let barrier = Arc::new(Barrier::new(2));
    let request = BEFORE_XMLTV_DOCUMENT_LOCK.scope(Arc::clone(&barrier), fix.guide_at(M3U_GUIDE));
    let publish = async {
        barrier.wait().await;
        for group in &mut groups {
            for channel in &mut group.channels {
                if channel.header.epg_channel_id.as_deref() == Some("old") {
                    channel.header.epg_channel_id = Some("festival".into());
                }
            }
        }
        republish(&fix, &mut groups, None).await;
        barrier.wait().await;
    };
    let view = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(request, publish).0 })
        .await
        .expect("XMLTV and the guide publisher must both make progress");
    assert_eq!(view.channel.iter().map(|channel| channel.id.as_str()).collect::<Vec<_>>(), ["festival"]);
    assert_eq!(
        view.programme.iter().map(|row| (row.channel.as_str(), row.title.as_str())).collect::<Vec<_>>(),
        [("festival", "festival airing")]
    );
}

#[tokio::test]
async fn catalog_movie_metadata_list_refresh_replaces_the_document_visibility() {
    for memory in [false, true] {
        for replace_epg in [true, false] {
            let (fix, mut groups, epg) = changing_listing(memory).await;
            if !replace_epg {
                // The same EPG can serve both listings. Its identity alone won't detect the new filter.
                publish_guide_ids(&fix, &epg.children[0], &["old", "festival", "schedule"]).await;
            }
            let view = guide_during_refresh(&fix, republish(&fix, &mut groups, replace_epg.then_some(&epg))).await;
            let mut headers: Vec<_> = view.channel.iter().map(|ch| ch.id.as_str()).collect();
            let mut programmes: Vec<_> =
                view.programme.iter().map(|p| (p.channel.as_str(), p.title.as_str())).collect();
            headers.sort_unstable();
            programmes.sort_unstable();
            assert_eq!(headers, ["festival", "schedule"], "memory={memory}, replace_epg={replace_epg}");
            assert_eq!(programmes, [("festival", "Catalogue film"), ("schedule", "Broadcaster film")]);
        }
    }
}

#[tokio::test]
async fn vod_catchup_listing_checks_guide_only_replacements_and_stops_after_one_retry() {
    for replacements in [1, 2] {
        let (fix, _, _) = changing_listing(false).await;
        let mut next = published_channel(&fix, "old").await;
        // With one change the second read must see an airing with no matching film. With two
        // changes both reads find a film, but neither result may advertise its archive.
        if replacements == 1 {
            next.programmes[0].episode_nums.clear();
        }
        let reads = fix.app.playlists.observe_video_batches();
        let barrier = Arc::new(Barrier::new(2));
        let request = REPLAY_LISTING_PAUSE
            .scope((ReplayListingStage::ResolvedReplay, replacements, Arc::clone(&barrier)), fix.streams("live"));
        let publish = async {
            for _ in 0..replacements {
                barrier.wait().await;
                publish_guide_ids(&fix, &next, &["old"]).await;
                barrier.wait().await;
            }
        };
        let rows = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(request, publish).0 })
            .await
            .expect("guide-only refresh and listing must both make progress");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["tv_archive"], 0);
        assert_eq!(rows[0]["tv_archive_duration"], 0);
        assert_eq!(reads.try_iter().count(), replacements);
    }
}

#[tokio::test]
async fn vod_catchup_listing_refresh_reselects_live_windows_and_rows() {
    for memory in [false, true] {
        for stage in [ReplayListingStage::SelectedLive, ReplayListingStage::ResolvedReplay] {
            let (fix, mut groups, epg) = changing_listing(memory).await;
            let replace_epg = stage == ReplayListingStage::SelectedLive;
            if !replace_epg {
                // The second race also exists when the guide file does not change: a playlist-only
                // refresh can publish different Live rows before the disk listing is reopened.
                let old = published_channel(&fix, "old").await;
                publish_guide_ids(&fix, &old, &["old", "festival"]).await;
            }
            let barrier = Arc::new(Barrier::new(2));
            let request = REPLAY_LISTING_PAUSE.scope((stage, 1, Arc::clone(&barrier)), fix.streams("live"));
            let publish = async {
                barrier.wait().await;
                republish(&fix, &mut groups, replace_epg.then_some(&epg)).await;
                barrier.wait().await;
            };
            let rows = tokio::time::timeout(Duration::from_secs(10), async { tokio::join!(request, publish).0 })
                .await
                .expect("refresh and listing must both make progress");
            let [row] = rows.as_slice() else { panic!("expected one live row") };
            assert_eq!(row["epg_channel_id"], "festival", "{stage:?}, memory={memory}");
            assert_eq!(row["tv_archive_duration"], 7, "{stage:?}, memory={memory}");
        }
    }
}
