use super::{
    guide_during_refresh, playlist_groups, publish_guide_ids, published_channel, republish, Epg, Fixture, PlaylistGroup,
};
use crate::repository::{ReplayListingStage, REPLAY_LISTING_PAUSE};
use std::{sync::Arc, time::Duration};
use tokio::sync::Barrier;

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
