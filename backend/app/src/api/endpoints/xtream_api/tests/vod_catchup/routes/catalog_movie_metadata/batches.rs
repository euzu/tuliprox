use super::{add_viewer_with_vod_bouquet, guide, Fixture};
use crate::repository::VideoBatchBackend;

async fn publish(memory: bool, [first, repeat, other]: [&str; 3]) -> Fixture {
    let t = chrono::Utc::now().timestamp() + 86_400;
    Fixture::with_config(
        &[(t, t + 1800, first), (t + 3600, t + 5400, repeat), (t + 7200, t + 9000, other)],
        |target, [_, a, b], _, channel| {
            target.use_memory_cache = memory;
            let options = &mut target.options.as_mut().unwrap().epg_output;
            options.vod_catchup.clear();
            options.catalog_movie_metadata.insert(channel.id.to_string());
            a.title = "Edition A".into();
            b.title = "Edition B".into();
            for (row, title) in channel.programmes.iter_mut().zip(["Schedule A", "Schedule A", "Schedule B"]) {
                row.title = Some(title.into());
            }
        },
    )
    .await
}

async fn assert_airing_titles(fix: &Fixture, viewer: &str, expected: [&str; 3]) {
    let view = guide(fix, viewer, "xtream").await;
    assert_eq!(view.programme.len(), expected.len(), "{viewer} must see all three airings");
    for (row, title) in view.programme.iter().zip(expected) {
        assert_eq!(row.title, [title], "{viewer} at {}", row.start);
    }
}

#[tokio::test]
async fn catalog_movie_metadata_reads_one_distinct_video_batch_per_xmltv_request() {
    for (memory, backend) in [(false, VideoBatchBackend::Disk), (true, VideoBatchBackend::Memory)] {
        let fix = publish(memory, ["movie/1356670", "movie/1356670", "movie/71"]).await;
        add_viewer_with_vod_bouquet(&fix, "bob", r#"[{"id":2,"name":"Previews"}]"#);
        let mut vids: Vec<_> =
            fix.streams("vod").await.iter().map(|m| u32::try_from(m["stream_id"].as_u64().unwrap()).unwrap()).collect();
        vids.sort_unstable();
        assert_eq!(vids.len(), 2);
        assert_ne!(vids[0], vids[1]);

        let reads = fix.app.playlists.observe_video_batches();
        for (viewer, expected) in
            [("alice", ["Edition A", "Edition A", "Edition B"]), ("bob", ["Schedule A", "Schedule A", "Edition B"])]
        {
            assert_airing_titles(&fix, viewer, expected).await;
            let mut batches: Vec<_> = reads.try_iter().collect();
            // VIDs within the batch are unordered; their multiplicity matters.
            for (_, ids) in &mut batches {
                ids.sort_unstable();
            }
            assert_eq!(batches, [(backend, vids.clone())], "{viewer}: A, A, B on {backend:?}");
        }
    }
}

#[tokio::test]
async fn catalog_movie_metadata_reads_no_video_batch_for_unlinked_airings() {
    for memory in [false, true] {
        // A visible, configured channel and a non-empty catalogue, but no matching movie IDs.
        let fix = publish(memory, ["movie/90", "movie/90", "movie/91"]).await;
        let reads = fix.app.playlists.observe_video_batches();
        assert_airing_titles(&fix, "alice", ["Schedule A", "Schedule A", "Schedule B"]).await;
        let batches: Vec<_> = reads.try_iter().collect();
        assert!(batches.is_empty(), "unlinked airings: {batches:?}, memory={memory}");
    }
}
