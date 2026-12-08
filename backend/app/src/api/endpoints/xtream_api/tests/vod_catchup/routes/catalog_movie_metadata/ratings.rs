use super::{
    add_second_edition, add_viewer_with_vod_bouquet, add_viewer_without_matching_vod, guide, Fixture, Guide, StatusCode,
};
use crate::{
    model::{M3uTargetOutput, TargetOutput},
    repository::{persist_playlist, TargetPlaylistPersistOptions},
};
use shared::model::{PlaylistGroup, PlaylistItem, StreamProperties, VideoStreamDetailProperties};
use std::sync::Arc;

#[tokio::test]
async fn catalog_movie_metadata_star_rating_follows_the_visible_vod_listing_without_republishing() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, [_, first, second], inputs, channel| {
        let options = &mut target.options.as_mut().unwrap().epg_output;
        options.vod_catchup.clear();
        options.catalog_movie_metadata.insert(channel.id.to_string());
        target.output.push(TargetOutput::M3u(M3uTargetOutput::default()));
        let row = &mut channel.programmes[0];
        row.title = Some("Broadcast title".into());
        row.is_new = true;
        row.catchup_id = None;

        first.title = "Rated edition".into();
        first.logo = "/api/v1/library/thumbnail/rated".into();
        let Some(StreamProperties::Video(rated)) = &mut first.additional_properties else { panic!("expected a movie") };
        rated.rating = Some(7.6);
        rated.rating_5based = Some(2.0); // A second scale is not a second review.
        rated.effective_rating = Some(8.2);
        add_second_edition(second, inputs);
        second.title = "Unrated edition".into();
        let Some(StreamProperties::Video(unrated)) = &mut second.additional_properties else {
            panic!("expected a movie")
        };
        unrated.imdb_rating = Some(9.1); // Raw enrichment is not the published score.
        unrated.tmdb_rating = Some(8.8);
    })
    .await;
    add_viewer_with_vod_bouquet(&fix, "bob", r#"[{"id":2,"name":"Previews"}]"#);
    add_viewer_without_matching_vod(&fix, "carol");

    for (replace, expected) in [(false, "7.6"), (true, "8.2")] {
        let mut config = (*fix.app.app_config.config.load_full()).clone();
        config.metadata_update.get_or_insert_with(Default::default).imdb.replace_rating = replace;
        fix.app.app_config.config.store(Arc::new(config));
        let films = fix.streams("vod").await;
        let listed = films.iter().find(|f| f["name"] == "Rated edition").unwrap()["rating"].as_str().unwrap();
        assert_eq!(listed, expected);
        let (status, xml) = fix.get("/xmltv.php?username=alice&password=pass&output=xtream").await;
        assert_eq!(status, StatusCode::OK);
        let view: Guide = quick_xml::de::from_str(&xml).unwrap();
        let [row] = view.programme.as_slice() else { panic!("expected the future airing") };
        assert_eq!(row.title, ["Rated edition"]);
        assert_eq!(row.archive, None);
        assert_eq!(row.score(), Some(format!("{listed}/10").as_str()), "replace_rating={replace}");
        assert!(!xml.contains("<rating"), "a star score is not a parental rating");
        let stars = xml.find("<star-rating>").unwrap();
        assert!(xml.find("<new/>").unwrap() < stars && stars < xml.find("<image ").unwrap());

        for (viewer, output, title) in [
            ("bob", "xtream", "Unrated edition"),
            ("carol", "xtream", "Broadcast title"),
            ("alice", "m3u", "Broadcast title"),
        ] {
            let view = guide(&fix, viewer, output).await;
            let [other] = view.programme.as_slice() else { panic!("expected the same airing for {viewer}") };
            assert_eq!(other.title, [title], "{viewer} on {output}");
            assert_eq!((&other.channel, &other.start, &other.stop), (&row.channel, &row.start, &row.stop));
            assert_eq!((other.score(), other.archive.as_ref()), (None, None));
        }
    }
}

#[tokio::test]
async fn catalog_movie_metadata_star_rating_keeps_a_real_five_point_scale_and_skips_invalid_scores() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = Fixture::with_config(
        &[(t, t + 3600, "movie/1356670"), (t + 3600, t + 7200, "movie/71")],
        |target, [_, first, second], _, channel| {
            target.options.as_mut().unwrap().epg_output.catalog_movie_metadata.insert(channel.id.to_string());
            for (item, title, ten, five) in [(first, "Five stars", 0.0, 3.75), (second, "Out of range", 11.0, 5.5)] {
                item.title = title.into();
                let Some(StreamProperties::Video(video)) = &mut item.additional_properties else {
                    panic!("expected a movie")
                };
                video.rating = Some(ten);
                video.rating_5based = Some(five);
            }
        },
    )
    .await;
    let view = guide(&fix, "alice", "xtream").await;
    let [five, invalid] = view.programme.as_slice() else { panic!("expected both films") };
    assert_eq!(five.title, ["Five stars"]);
    assert_eq!(five.score(), Some("3.75/5"));
    assert_eq!(invalid.title, ["Out of range"]);
    assert_eq!(invalid.score(), None);
}

#[tokio::test]
async fn catalog_movie_metadata_content_rating_uses_only_the_visible_editions_label() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, [_, first, second], inputs, channel| {
        let options = &mut target.options.as_mut().unwrap().epg_output;
        options.vod_catchup.clear();
        options.catalog_movie_metadata.insert(channel.id.to_string());
        target.output.push(TargetOutput::M3u(M3uTargetOutput::default()));
        channel.programmes[0].title = Some("Broadcast title".into());
        channel.programmes[0].catchup_id = None;

        first.title = "Classified edition".into();
        let Some(StreamProperties::Video(classified)) = &mut first.additional_properties else {
            panic!("expected a movie")
        };
        classified.details = Some(VideoStreamDetailProperties {
            mpaa_rating: Some("PG-13".into()),
            age: Some("13".into()),
            ..Default::default()
        });
        add_second_edition(second, inputs);
        second.title = "Scored edition".into();
        let Some(StreamProperties::Video(scored)) = &mut second.additional_properties else {
            panic!("expected a movie")
        };
        scored.rating = Some(7.6);
        scored.is_adult = 1;
        scored.details = Some(VideoStreamDetailProperties {
            mpaa_rating: Some(" \t\u{1} ".into()),
            age: Some("18".into()),
            ..Default::default()
        });
    })
    .await;
    add_viewer_with_vod_bouquet(&fix, "bob", r#"[{"id":2,"name":"Previews"}]"#);
    add_viewer_without_matching_vod(&fix, "carol");

    for (viewer, output, title, label, score) in [
        ("alice", "xtream", "Classified edition", Some("PG-13"), None),
        ("bob", "xtream", "Scored edition", None, Some("7.6/10")),
        ("carol", "xtream", "Broadcast title", None, None),
        ("alice", "m3u", "Broadcast title", None, None),
    ] {
        let view = guide(&fix, viewer, output).await;
        let [row] = view.programme.as_slice() else { panic!("expected one airing for {viewer}") };
        assert_eq!(row.title, [title], "{viewer} on {output}");
        assert_eq!((row.content_rating(), row.score()), (label, score), "{viewer} on {output}");
        assert_eq!(row.archive, None);
    }
}

#[tokio::test]
async fn catalog_movie_metadata_content_rating_clears_on_catalogue_publication_alone() {
    const LABEL: &str = "12 ans & plus";
    const M3U: &str = "/xmltv.php?username=alice&password=pass&output=m3u";
    let t = chrono::Utc::now().timestamp() - 7200;
    let mut groups = Vec::new();
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, items, inputs, channel| {
        target.options.as_mut().unwrap().epg_output.catalog_movie_metadata.insert(channel.id.to_string());
        target.output.push(TargetOutput::M3u(M3uTargetOutput::default()));
        channel.programmes[0].title = Some("Broadcast title".into());
        channel.programmes[0].is_new = true;
        items[1].title = "First edition".into();
        add_second_edition(&mut items[2], inputs);
        for (item, label) in items[1..].iter_mut().zip([LABEL, "R"]) {
            let Some(StreamProperties::Video(video)) = &mut item.additional_properties else {
                panic!("expected a movie")
            };
            video.rating = Some(8.2);
            video.details.get_or_insert_with(Default::default).mpaa_rating = Some(label.into());
        }
        groups.extend(items.iter().map(|item| PlaylistGroup {
            id: 1,
            title: item.group.clone(),
            xtream_cluster: item.xtream_cluster,
            channels: vec![PlaylistItem::from(item)],
        }));
    })
    .await;
    let (status, xml) = fix.get("/xmltv.php?username=alice&password=pass&output=xtream").await;
    assert_eq!(status, StatusCode::OK);
    let view: Guide = quick_xml::de::from_str(&xml).unwrap();
    let [airing] = view.programme.as_slice() else { panic!("expected one airing") };
    assert_eq!(airing.title, ["First edition"]);
    assert_eq!(airing.archive.as_deref(), Some(t.to_string().as_str()));
    assert_eq!((airing.content_rating(), airing.score()), (Some(LABEL), Some("8.2/10")));
    let rating = xml.find("<rating>").unwrap();
    assert!(xml.find("<new/>").unwrap() < rating && rating < xml.find("<star-rating>").unwrap());
    let (status, broadcast) = fix.get(M3U).await;
    assert_eq!(status, StatusCode::OK);
    assert!(broadcast.contains("<title>Broadcast title</title>"));

    // Both editions remain visible; clearing the first one's label must not substitute the second one's R.
    let Some(StreamProperties::Video(first)) = &mut groups[1].channels[0].header.additional_properties else {
        panic!("expected a movie")
    };
    first.details.as_mut().unwrap().mpaa_rating = None;
    persist_playlist(
        &fix.app.app_config,
        &mut groups,
        None,
        &fix.target,
        Some(&fix.app.playlists),
        TargetPlaylistPersistOptions::default(),
    )
    .await
    .unwrap();
    let view = guide(&fix, "alice", "xtream").await;
    let [row] = view.programme.as_slice() else { panic!("expected the same airing") };
    assert_eq!(row.content_rating(), None);
    assert_eq!((&row.title, row.score()), (&airing.title, airing.score()));
    assert_eq!(
        (&row.channel, &row.start, &row.stop, &row.archive),
        (&airing.channel, &airing.start, &airing.stop, &airing.archive)
    );
    assert_eq!(fix.get(M3U).await, (StatusCode::OK, broadcast));
}
