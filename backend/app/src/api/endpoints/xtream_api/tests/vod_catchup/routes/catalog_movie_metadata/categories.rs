use super::{add_second_edition, add_viewer_with_vod_bouquet, add_viewer_without_matching_vod, guide, Fixture};
use crate::{
    model::{overrides::apply_override, ConfigTarget, M3uTargetOutput, TargetOutput},
    repository::{persist_playlist, TargetPlaylistPersistOptions},
};
use shared::model::{
    EpgCategory, EpgChannel, FieldDelta, ItemOverride, PlaylistGroup, PlaylistItem, StreamProperties,
    VideoStreamDetailProperties,
};

fn documentary_listing(target: &mut ConfigTarget, channel: &mut EpgChannel) {
    let options = &mut target.options.as_mut().unwrap().epg_output;
    options.vod_catchup.clear();
    options.catalog_movie_metadata.insert(channel.id.to_string());
    let row = &mut channel.programmes[0];
    row.title = Some("Schedule title".into());
    row.categories.push(EpgCategory { value: "Documental".into(), lang: Some("es".into()) });
}

#[tokio::test]
async fn catalog_movie_metadata_orders_categories_from_only_the_viewers_edition() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, [_, first, second], inputs, channel| {
        documentary_listing(target, channel);
        target.output.push(TargetOutput::M3u(M3uTargetOutput::default()));
        add_second_edition(second, inputs);
        for (edition, genres) in [
            (first, "Drama"),
            (second, " Cine & ensayo, documental, , \u{1}, Historia, FILM, Documentary, CINE & ENSAYO "),
        ] {
            let Some(StreamProperties::Video(video)) = &mut edition.additional_properties else {
                panic!("expected a movie")
            };
            video.details = Some(VideoStreamDetailProperties { genre: Some(genres.into()), ..Default::default() });
        }
    })
    .await;
    add_viewer_with_vod_bouquet(&fix, "bob", r#"[{"id":2,"name":"Previews"}]"#);
    add_viewer_without_matching_vod(&fix, "carol");

    let broadcast = &[("Documental", Some("es"))][..];
    for (viewer, output, categories) in [
        ("alice", "xtream", &[("Film", None), ("Drama", None)][..]),
        ("bob", "xtream", &[("Documentary", None), ("Film", None), ("Cine & ensayo", None), ("Historia", None)][..]),
        ("carol", "xtream", broadcast),
        ("alice", "m3u", broadcast),
    ] {
        let view = guide(&fix, viewer, output).await;
        let [row] = view.programme.as_slice() else { panic!("expected one airing for {viewer} on {output}") };
        assert_eq!(row.categories(), categories, "{viewer} on {output}");
    }
}

#[tokio::test]
async fn catalog_movie_metadata_follows_genre_overrides_without_republishing_the_epg() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let mut groups = Vec::new();
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, items, _, channel| {
        documentary_listing(target, channel);
        groups.extend(items.iter().map(|item| PlaylistGroup {
            id: 1,
            title: item.group.clone(),
            xtream_cluster: item.xtream_cluster,
            channels: vec![PlaylistItem::from(item)],
        }));
    })
    .await;

    let original = guide(&fix, "alice", "xtream").await;
    let [airing] = original.programme.as_slice() else { panic!("expected one published airing") };
    assert_eq!(airing.categories(), [("Film", None)], "an edition without genres is still a film");

    for (genre, expected) in [
        (FieldDelta::Set("Documental".into()), &[("Documentary", None), ("Film", None)][..]),
        (FieldDelta::Clear, &[("Film", None)][..]),
    ] {
        apply_override(&mut groups[1].channels[0].header, &ItemOverride { genre, ..Default::default() });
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
        let updated = guide(&fix, "alice", "xtream").await;
        let [row] = updated.programme.as_slice() else { panic!("expected the same airing after the catalogue update") };
        assert_eq!((&row.channel, &row.start, &row.stop), (&airing.channel, &airing.start, &airing.stop));
        assert_eq!(row.categories(), expected);
    }
}
