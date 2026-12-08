use super::{
    add_second_edition, add_viewer_with_vod_bouquet, add_viewer_without_matching_vod, guide, Fixture, Guide, StatusCode,
};
use crate::{
    model::{overrides::apply_override, ConfigInput, M3uTargetOutput, TargetOutput},
    repository::{persist_playlist, TargetPlaylistPersistOptions},
};
use shared::model::{
    FieldDelta, ItemOverride, PlaylistGroup, PlaylistItem, StreamProperties, VideoStreamDetailProperties,
    XtreamPlaylistItem,
};

fn dated_editions([_, first, second]: &mut [XtreamPlaylistItem; 3], inputs: &mut Vec<ConfigInput>) {
    add_second_edition(second, inputs);
    for (item, title, year, release) in
        [(first, "First edition", Some(2019), "2020-01-10"), (second, "Second edition", None, "2021-06-15")]
    {
        item.title = title.into();
        let Some(StreamProperties::Video(video)) = &mut item.additional_properties else { panic!("expected a movie") };
        video.year = year;
        video.details = Some(VideoStreamDetailProperties {
            release_date: Some(release.into()),
            director: Some("Ana Ruiz".into()),
            ..Default::default()
        });
    }
}

async fn listed_year(fix: &Fixture, viewer: &str, title: &str) -> Option<String> {
    let (status, body) =
        fix.get(&format!("/player_api.php?username={viewer}&password=pass&action=get_vod_streams")).await;
    assert_eq!(status, StatusCode::OK);
    let films: Vec<serde_json::Value> = serde_json::from_str(&body).unwrap();
    let film = films.iter().find(|f| f["name"] == title).expect("edition in the viewer's listing");
    film.get("year").map(|year| year.as_str().unwrap().to_owned())
}

#[tokio::test]
async fn catalog_movie_metadata_writes_the_visible_editions_listing_year_between_credits_and_categories() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, items, inputs, channel| {
        let options = &mut target.options.as_mut().unwrap().epg_output;
        options.vod_catchup.clear();
        options.catalog_movie_metadata.insert(channel.id.to_string());
        target.output.push(TargetOutput::M3u(M3uTargetOutput::default()));
        channel.programmes[0].title = Some("Broadcast title".into());
        channel.programmes[0].catchup_id = None;
        dated_editions(items, inputs);
    })
    .await;
    add_viewer_with_vod_bouquet(&fix, "bob", r#"[{"id":2,"name":"Previews"}]"#);
    add_viewer_without_matching_vod(&fix, "carol");

    for (viewer, title, expected) in [("alice", "First edition", "2019"), ("bob", "Second edition", "2021")] {
        let listed = listed_year(&fix, viewer, title).await;
        assert_eq!(listed.as_deref(), Some(expected));
        let (status, xml) = fix.get(&format!("/xmltv.php?username={viewer}&password=pass&output=xtream")).await;
        assert_eq!(status, StatusCode::OK);
        let view: Guide = quick_xml::de::from_str(&xml).unwrap();
        let [row] = view.programme.as_slice() else { panic!("expected one airing for {viewer}") };
        assert_eq!(row.title, [title]);
        assert_eq!(row.archive, None);
        assert_eq!(row.date, listed, "{viewer} must see the year from {title}");
        let date = xml.find("<date>").unwrap();
        assert!(xml.find("</credits>").unwrap() < date && date < xml.find("<category>").unwrap());
    }
    for (viewer, output) in [("carol", "xtream"), ("alice", "m3u")] {
        let view = guide(&fix, viewer, output).await;
        let [row] = view.programme.as_slice() else { panic!("expected the broadcaster's listing") };
        assert_eq!(row.title, ["Broadcast title"]);
        assert_eq!(row.date, None, "{viewer} on {output}");
        assert_eq!(row.archive, None);
    }
}

#[tokio::test]
async fn catalog_movie_metadata_follows_release_date_overrides_without_republishing_the_epg() {
    let t = chrono::Utc::now().timestamp() - 7200;
    let mut groups = Vec::new();
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, items, inputs, channel| {
        target.options.as_mut().unwrap().epg_output.catalog_movie_metadata.insert(channel.id.to_string());
        dated_editions(items, inputs);
        groups.extend(items.iter().map(|item| PlaylistGroup {
            id: 1,
            title: item.group.clone(),
            xtream_cluster: item.xtream_cluster,
            channels: vec![PlaylistItem::from(item)],
        }));
    })
    .await;
    let original = guide(&fix, "alice", "xtream").await;
    let [airing] = original.programme.as_slice() else { panic!("expected one airing") };
    assert_eq!(airing.archive.as_deref(), Some(t.to_string().as_str()));
    assert_eq!(airing.date.as_deref(), Some("2019"));

    // Both editions stay visible. Clearing the first one's date must not borrow the second one's year.
    for (release_date, expected) in [(FieldDelta::Set("2024-05-01".into()), Some("2024")), (FieldDelta::Clear, None)] {
        apply_override(&mut groups[1].channels[0].header, &ItemOverride { release_date, ..Default::default() });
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
        let listed = listed_year(&fix, "alice", "First edition").await;
        assert_eq!(listed.as_deref(), expected);
        let view = guide(&fix, "alice", "xtream").await;
        let [row] = view.programme.as_slice() else { panic!("expected the same airing") };
        assert_eq!(row.title, ["First edition"]);
        assert_eq!(row.date, listed);
        assert_eq!(
            (&row.channel, &row.start, &row.stop, &row.archive),
            (&airing.channel, &airing.start, &airing.stop, &airing.archive)
        );
    }
}
