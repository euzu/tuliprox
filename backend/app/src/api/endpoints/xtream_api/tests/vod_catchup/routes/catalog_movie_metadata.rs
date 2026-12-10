use super::{super::playlist_groups, add_second_edition, movie_properties, Fixture, StatusCode};
use crate::{
    model::{ConfigTarget, M3uTargetOutput, TargetOutput},
    repository::{persist_playlist, TargetPlaylistPersistOptions},
};
use serde::Deserialize;
use shared::model::{EpgCategory, EpgChannel, PlaylistGroup, VideoStreamDetailProperties};
use std::sync::Arc;

mod airings;
mod artwork;
mod batches;
mod categories;
mod ratings;
mod refresh;
mod year;

#[derive(Deserialize)]
struct Guide {
    #[serde(default)]
    programme: Vec<Row>,
}

#[derive(Deserialize)]
struct Row {
    #[serde(rename = "@channel")]
    channel: String,
    #[serde(rename = "@start")]
    start: String,
    #[serde(rename = "@stop")]
    stop: String,
    #[serde(rename = "@catchup-id")]
    archive: Option<String>,
    title: Vec<String>,
    desc: Option<String>,
    credits: Option<Credits>,
    date: Option<String>,
    #[serde(rename = "category", default)]
    categories: Vec<Category>,
    icon: Option<Icon>,
    live: Option<()>,
    rating: Option<Rating>,
    #[serde(rename = "star-rating")]
    star_rating: Option<Rating>,
    #[serde(rename = "image", default)]
    images: Vec<Image>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Rating {
    value: String,
}

#[derive(Deserialize)]
struct Icon {
    #[serde(rename = "@src")]
    src: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Image {
    #[serde(rename = "@type")]
    kind: String,
    #[serde(rename = "$text")]
    url: String,
}

#[derive(Deserialize)]
struct Category {
    #[serde(rename = "$text")]
    text: String,
    #[serde(rename = "@lang")]
    lang: Option<String>,
}

impl Row {
    fn content_rating(&self) -> Option<&str> { self.rating.as_ref().map(|rating| rating.value.as_str()) }

    fn score(&self) -> Option<&str> { self.star_rating.as_ref().map(|rating| rating.value.as_str()) }

    fn categories(&self) -> Vec<(&str, Option<&str>)> {
        self.categories.iter().map(|cat| (cat.text.as_str(), cat.lang.as_deref())).collect()
    }
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct Credits {
    #[serde(rename = "$value", default)]
    entries: Vec<Credit>,
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Credit {
    Director(String),
    Actor {
        #[serde(rename = "$text")]
        name: String,
        #[serde(rename = "@role")]
        role: Option<String>,
    },
}

async fn guide_xml(fix: &Fixture, user: &str, output: &str) -> String {
    let (status, body) = fix.get(&format!("/xmltv.php?username={user}&password=pass&output={output}")).await;
    assert_eq!(status, StatusCode::OK);
    body
}

async fn guide(fix: &Fixture, user: &str, output: &str) -> Guide {
    quick_xml::de::from_str(&guide_xml(fix, user, output).await).unwrap()
}

fn configure_metadata_only(target: &mut ConfigTarget, channel: &EpgChannel) {
    let options = &mut target.options.as_mut().unwrap().epg_output;
    options.vod_catchup.clear();
    options.catalog_movie_metadata = [channel.id.as_ref()].into();
}

async fn republish_catalogue(fix: &Fixture, groups: &mut [PlaylistGroup]) {
    persist_playlist(
        &fix.app.app_config,
        groups,
        None,
        &fix.target,
        Some(&fix.app.playlists),
        TargetPlaylistPersistOptions::default(),
    )
    .await
    .unwrap();
}

fn add_viewer_with_vod_bouquet(fix: &Fixture, username: &str, bouquet: &str) {
    let mut proxy = (*fix.app.app_config.api_proxy.load_full().unwrap()).clone();
    let mut viewer = (*proxy.user[0].credentials[0]).clone();
    viewer.username = username.into();
    proxy.user[0].credentials.push(Arc::new(viewer));
    fix.app.app_config.set_api_proxy(proxy).unwrap();
    let dir = fix.dir.path().join("users").join(username);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("xtream_vod_bouquet.json"), bouquet).unwrap();
}

fn add_viewer_without_matching_vod(fix: &Fixture, username: &str) {
    // Select a group with no matching film; do not rely on the meaning of an empty whitelist.
    add_viewer_with_vod_bouquet(fix, username, r#"[{"id":99,"name":"Other films"}]"#);
}

#[tokio::test]
async fn catalog_movie_metadata_presents_the_same_future_airing_to_two_viewers() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = Fixture::with_config(
        &[(t, t + 7200, "movie/562299"), (t + 7200, t + 7400, "movie/99")],
        |target, items, _, channel| {
            configure_metadata_only(target, channel);
            target.output.push(TargetOutput::M3u(M3uTargetOutput::default()));
            let row = &mut channel.programmes[0];
            row.title = Some("Eva en août".into());
            row.desc = Some("Schedule synopsis".into());
            row.catchup_id = None;
            let no_match = &mut channel.programmes[1];
            no_match.title = Some("Unmatched airing".into());
            no_match.is_live = true;
            no_match.catchup_id = Some("opaque:provider-17".into());
            items[1].title = "La virgen de agosto".into();
            movie_properties(&mut items[1]).tmdb = Some(562_299);
        },
    )
    .await;
    add_viewer_with_vod_bouquet(&fix, "bob", r#"[{"id":2,"name":"Previews"}]"#);

    let alice = guide(&fix, "alice", "xtream").await;
    let bob = guide(&fix, "bob", "xtream").await;
    // Xtream is first in this mixed target. The URL actually handed to an M3U player must
    // select its own guide even though this target has no vod_catchup configuration.
    let (status, playlist) = fix.get("/get.php?username=alice&password=pass&type=m3u_plus").await;
    assert_eq!(status, StatusCode::OK);
    let header = playlist.lines().next().unwrap();
    let link = |attr| header.split_once(attr).unwrap().1.split('"').next().unwrap();
    assert_eq!(link(" url-tvg=\""), link(" x-tvg-url=\""));
    let url = url::Url::parse(link(" url-tvg=\"")).unwrap();
    let (status, m3u) = fix.get(&url[url::Position::BeforePath..url::Position::AfterQuery]).await;
    assert_eq!(status, StatusCode::OK);
    let m3u: Guide = quick_xml::de::from_str(&m3u).unwrap();
    let [edition, unmatched] = alice.programme.as_slice() else { panic!("expected two airings") };
    assert_eq!(edition.title, ["La virgen de agosto"]);
    assert!(edition.desc.is_none(), "do not fill a sparse edition with broadcast text");
    assert_eq!(unmatched.title, ["Unmatched airing"]);
    assert_eq!(unmatched.archive.as_deref(), Some("opaque:provider-17"));
    assert_eq!(unmatched.live, Some(()));
    for (view, other) in [("Bob's Xtream guide", &bob.programme[0]), ("Alice's M3U guide", &m3u.programme[0])] {
        assert_eq!(other.title, ["Eva en août"], "{view}");
        assert_eq!(other.desc.as_deref(), Some("Schedule synopsis"));
        assert_eq!((&other.channel, &other.start, &other.stop), (&edition.channel, &edition.start, &edition.stop));
        assert_eq!((other.archive.as_ref(), edition.archive.as_ref()), (None, None));
    }
    fix.bouquet("live", "Hidden");
    assert!(guide(&fix, "alice", "xtream").await.programme.is_empty());
    assert_eq!(guide(&fix, "bob", "xtream").await.programme.len(), 2);
}

#[tokio::test]
async fn catalog_movie_metadata_all_respects_the_published_key_for_live_only_viewers() {
    let t = chrono::Utc::now().timestamp() - 7200;
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, [live, movie, _], _, channel| {
        target.use_memory_cache = false;
        let options = &mut target.options.as_mut().unwrap().epg_output;
        options.vod_catchup.clear();
        options.catalog_movie_metadata = shared::model::CatalogMovieMetadataScope::All;
        options.adopt_guide_id_case = false;
        channel.id = "Festival.Mix".into();
        live.epg_channel_id = Some("festival.mix".into());
        channel.programmes[0].title = Some("Broadcast title".into());
        channel.programmes[0].catchup_id = Some("provider-archive".into());
        movie.title = "Catalogue title".into();
    })
    .await;
    let template = published_channel(&fix, "Festival.Mix").await;
    restrict_to_live(&fix);
    let reads = fix.app.playlists.observe_video_batches();
    let refreshed = guide_during_refresh(&fix, publish_guide_ids(&fix, &template, &["Festival.MIX"])).await;
    assert_alias_guide(&refreshed, Some(("Festival.MIX", "Broadcast title", Some("provider-archive"))));
    let ambiguous =
        guide_during_refresh(&fix, publish_guide_ids(&fix, &template, &["Festival.Mix", "FESTIVAL.MIX"])).await;
    assert_alias_guide(&ambiguous, None);
    assert!(reads.try_iter().next().is_none(), "a Live-only viewer must not read the Video catalogue");
}

#[tokio::test]
async fn catalog_movie_metadata_publication_change_reloads_the_visible_channel_and_its_film() {
    let t = chrono::Utc::now().timestamp();
    for adopt in [false, true] {
        let mut groups = Vec::new();
        let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, items, _, channel| {
            let options = &mut target.options.as_mut().unwrap().epg_output;
            options.catalog_movie_metadata = shared::model::CatalogMovieMetadataScope::All;
            options.adopt_guide_id_case = adopt;
            options.vod_catchup.clear();
            items[0].epg_channel_id = Some(if adopt { "Cine" } else { "cine" }.into());
            items[1].title = "First film".into();
            items[2].title = "Second film".into();
            channel.id = "Cine".into();
            channel.programmes[0].catchup_id = None;
            groups = playlist_groups(items);
        })
        .await;
        let old = published_channel(&fix, "Cine").await;
        let mut channel = old.clone();
        channel.id = "CINE".into();
        let row = &mut channel.programmes[0];
        row.title = Some("Broadcaster title".into());
        row.episode_nums[0].value = "movie/71".into();
        let mut epg = crate::model::Epg { children: vec![Arc::new(channel)], ..Default::default() };
        if adopt {
            groups[0].channels[0].header.epg_channel_id = Some("CINE".into());
            // Cine still has a schedule, but the viewer's new Live listing exposes only CINE.
            // Reusing the previous exact key would disclose the wrong channel.
            epg.children.push(Arc::new(old));
        }
        let refreshed = guide_during_refresh(&fix, async {
            persist_playlist(
                &fix.app.app_config,
                &mut groups,
                Some(&epg),
                &fix.target,
                Some(&fix.app.playlists),
                TargetPlaylistPersistOptions::default(),
            )
            .await
            .unwrap();
        })
        .await;
        assert_alias_guide(&refreshed, Some(("CINE", "Second film", None)));
    }
}

#[tokio::test]
async fn catalog_movie_metadata_all_preserves_configured_replay_when_the_editorial_alias_is_ambiguous() {
    const XMLTV: &str = "/xmltv.php?username=alice&password=pass&output=xtream";
    let t = chrono::Utc::now().timestamp() - 7200;
    let epoch = t.to_string();
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, [live, movie, _], _, channel| {
        let options = &mut target.options.as_mut().unwrap().epg_output;
        options.adopt_guide_id_case = false;
        options.vod_catchup = [("Cine".into(), 7u16.try_into().unwrap())].into();
        live.epg_channel_id = Some("cine".into());
        channel.id = "Cine".into();
        channel.programmes[0].title = Some("Broadcast title".into());
        movie.title = "Catalogue title".into();
    })
    .await;
    // Normal feed merging folds these spellings. Exercise the XMLTV reader with both keys already published.
    let template = published_channel(&fix, "Cine").await;
    publish_guide_ids(&fix, &template, &["Cine", "CINE"]).await;
    let off = fix.guide_at(XMLTV).await;
    let airing = off.programme.iter().find(|p| p.channel == "Cine").expect("configured channel with metadata off");
    assert_eq!(airing.title, "Broadcast title");
    assert_eq!(airing.replay.as_deref(), Some(epoch.as_str()));
    fix.assert_replay(&fix.vid, &epoch, Some("feature")).await;

    fix.mutate_sources(|s| {
        let options = &mut Arc::make_mut(&mut s.sources[0].targets[0]).options.as_mut().unwrap().epg_output;
        options.catalog_movie_metadata = shared::model::CatalogMovieMetadataScope::All;
    });
    assert_alias_guide(&fix.guide_at(XMLTV).await, Some(("Cine", "Broadcast title", Some(&epoch))));
    fix.assert_replay(&fix.vid, &epoch, Some("feature")).await;

    fix.bouquet("live", "Hidden");
    assert_alias_guide(&fix.guide_at(XMLTV).await, None);

    fix.bouquet("live", "Sports");
    restrict_to_live(&fix);
    let reads = fix.app.playlists.observe_video_batches();
    assert_alias_guide(&fix.guide_at(XMLTV).await, Some(("Cine", "Broadcast title", None)));
    assert!(reads.try_iter().next().is_none(), "a Live-only viewer must not read the Video catalogue");
}

/// These guides have one airing per channel. A hidden alias must appear in neither XMLTV section.
#[track_caller]
fn assert_alias_guide(view: &super::XmlGuide, expected: Option<(&str, &str, Option<&str>)>) {
    let headers: Vec<_> = view.channel.iter().map(|ch| ch.id.as_str()).collect();
    let airings: Vec<_> =
        view.programme.iter().map(|p| (p.channel.as_str(), p.title.as_str(), p.replay.as_deref())).collect();
    assert_eq!(headers, expected.map(|(id, ..)| id).as_slice(), "channel declarations");
    assert_eq!(airings, expected.as_slice(), "airing channel, title and replay marker");
}

fn restrict_to_live(fix: &Fixture) {
    let mut proxy = (*fix.app.app_config.api_proxy.load_full().unwrap()).clone();
    let viewer = Arc::make_mut(&mut proxy.user[0].credentials[0]);
    viewer.raw_output_clusters = Some(shared::model::ClusterFlags::Live);
    viewer.resolve_plan(&std::collections::HashMap::new());
    fix.app.app_config.set_api_proxy(proxy).unwrap();
}

async fn published_channel(fix: &Fixture, id: &str) -> EpgChannel {
    crate::repository::epg_query_channel_by_storage_key(&fix.app.app_config.file_locks, &fix.epg_path(), &id.into())
        .await
        .unwrap()
        .expect("published channel")
}

async fn publish_guide_ids(fix: &Fixture, template: &EpgChannel, ids: &[&str]) {
    let children = ids.iter().map(|&id| Arc::new(EpgChannel { id: id.into(), ..template.clone() })).collect();
    let epg = crate::model::Epg { children, ..Default::default() };
    crate::repository::epg_write_for_target(
        &fix.app.app_config.config.load(),
        &fix.app.app_config.file_locks,
        &fix.target,
        fix.dir.path(),
        Some(&epg),
        &fix.target.output[0],
        None,
    )
    .await
    .unwrap();
}

/// Publish a new EPG after the request has read Live visibility but before it starts its two XMLTV passes.
async fn guide_during_refresh(fix: &Fixture, refresh: impl std::future::Future<Output = ()>) -> super::XmlGuide {
    use crate::repository::BEFORE_XMLTV_DOCUMENT_LOCK;

    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let request = BEFORE_XMLTV_DOCUMENT_LOCK
        .scope(barrier.clone(), fix.guide_at("/xmltv.php?username=alice&password=pass&output=xtream"));
    let publish = async {
        barrier.wait().await;
        refresh.await;
        barrier.wait().await;
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), async { tokio::join!(request, publish).0 })
        .await
        .expect("XMLTV and the guide publisher must both make progress")
}

#[tokio::test]
async fn catalog_movie_metadata_selects_one_edition_before_testing_its_title_or_archive() {
    let now = chrono::Utc::now().timestamp();
    let past = now - 7200;
    for memory in [false, true] {
        let fix = Fixture::with_config(
            &[(past, past + 3600, "movie/1356670"), (now + 3600, now + 8000, "movie/1356670")],
            |target, items, inputs, channel| {
                target.use_memory_cache = memory;
                target.options.as_mut().unwrap().epg_output.catalog_movie_metadata = [channel.id.as_ref()].into();
                for row in &mut channel.programmes {
                    row.title = Some("Guide title".into());
                    row.desc = Some("Guide text".into());
                    row.icon = Some("https://1.1.1.1/broadcast.jpg".into());
                    row.categories.push(EpgCategory { value: "Documental".into(), lang: Some("es".into()) });
                }
                channel.programmes[1].is_live = true;
                items[1].title = " ".into();
                items[1].name = "".into();
                items[1].logo = "https://8.8.8.8/untitled.jpg".into();
                let first = movie_properties(&mut items[1]);
                first.name = "".into();
                first.year = Some(1963);
                first.details = Some(VideoStreamDetailProperties {
                    mpaa_rating: Some("PG".into()),
                    backdrop_path: Some(vec!["https://8.8.8.8/untitled-wide.jpg".into()]),
                    ..Default::default()
                });
                add_second_edition(&mut items[2], inputs);
                items[2].title = "Después del funeral".into();
                movie_properties(&mut items[2]).details = Some(VideoStreamDetailProperties {
                    o_name: Some("Murder at the Gallop".into()),
                    ..Default::default()
                });
            },
        )
        .await;
        let epoch = past.to_string();
        let broadcast = ("Documental", Some("es"));
        for (group, titles, desc, category, archive) in [
            (None, vec!["Guide title"], Some("Guide text"), broadcast, Some(epoch.as_str())),
            (
                Some("Previews"),
                vec!["Después del funeral", "Murder at the Gallop"],
                None,
                ("Film", None),
                Some(epoch.as_str()),
            ),
            (Some("Other"), vec!["Guide title"], Some("Guide text"), broadcast, None),
        ] {
            if let Some(group) = group {
                fix.bouquet("vod", group);
            }
            let response = guide(&fix, "alice", "xtream").await;
            let [ended, future] = response.programme.as_slice() else { panic!("expected both airings") };
            for row in [ended, future] {
                assert_eq!(row.title, titles, "group={group:?}, memory={memory}");
                assert_eq!(row.desc.as_deref(), desc);
                assert_eq!(row.categories(), [category], "group={group:?}, memory={memory}");
                let expected_icon = (group != Some("Previews")).then_some("https://1.1.1.1/broadcast.jpg");
                assert_eq!(row.icon.as_ref().map(|icon| icon.src.as_str()), expected_icon);
                assert!(row.images.is_empty(), "the untitled edition must not supply catalogue artwork");
                assert!(row.date.is_none(), "the untitled edition must not supply its year");
                assert_eq!(row.content_rating(), None, "the untitled edition must not supply its classification");
            }
            assert_eq!(ended.archive.as_deref(), archive);
            assert_eq!(future.archive, None);
            assert_eq!(ended.live, None);
            assert_eq!(future.live, Some(()));
        }
    }
}

#[tokio::test]
async fn catalog_movie_metadata_writes_only_the_selected_editions_synopsis() {
    const GUIDE_DESC: &str = "Synopsis from the broadcaster.";
    const SECOND_PLOT: &str = "Synopsis stored on the second edition.";
    let start = chrono::Utc::now() + chrono::Duration::days(1);
    let stop = start + chrono::Duration::minutes(90);
    let fix = Fixture::with_config(
        &[(start.timestamp(), stop.timestamp(), "movie/1356670")],
        |target, [_, first, second], inputs, channel| {
            configure_metadata_only(target, channel);
            let airing = &mut channel.programmes[0];
            airing.title = Some("Schedule title".into());
            airing.desc = Some(GUIDE_DESC.into());
            airing.catchup_id = None;

            first.title = "First edition".into();
            add_second_edition(second, inputs);
            second.title = "Second edition".into();
            movie_properties(second).details =
                Some(VideoStreamDetailProperties { plot: Some(SECOND_PLOT.into()), ..Default::default() });
        },
    )
    .await;

    // All three viewers see the live channel. Only their VOD bouquets differ; Alice's is unrestricted.
    add_viewer_with_vod_bouquet(&fix, "bob", r#"[{"id":2,"name":"Previews"}]"#);
    add_viewer_without_matching_vod(&fix, "carol");

    let start = start.format("%Y%m%d%H%M%S +0000").to_string();
    let stop = stop.format("%Y%m%d%H%M%S +0000").to_string();
    for (viewer, title, synopsis) in [
        ("alice", "First edition", None),
        ("carol", "Schedule title", Some(GUIDE_DESC)),
        ("bob", "Second edition", Some(SECOND_PLOT)),
    ] {
        let response = guide(&fix, viewer, "xtream").await;
        let [row] = response.programme.as_slice() else { panic!("{viewer} must see exactly one airing") };
        assert_eq!((row.channel.as_str(), &row.start, &row.stop), ("f1.calendar", &start, &stop), "{viewer}");
        assert_eq!(row.archive, None, "{viewer}");
        assert_eq!(row.title, [title], "{viewer}");
        assert_eq!(row.desc.as_deref(), synopsis, "{viewer}: synopsis for {title}");
    }
}

#[tokio::test]
async fn catalog_movie_metadata_writes_directors_before_cast_in_the_selected_editions_credits() {
    let start = chrono::Utc::now() + chrono::Duration::days(1);
    let stop = start + chrono::Duration::minutes(90);
    let fix = Fixture::with_config(
        &[(start.timestamp(), stop.timestamp(), "movie/1356670")],
        |target, [_, first, second], inputs, channel| {
            configure_metadata_only(target, channel);
            let airing = &mut channel.programmes[0];
            airing.title = Some("Schedule title".into());
            airing.desc = Some("Broadcast synopsis".into());
            airing.catchup_id = None;

            add_second_edition(second, inputs);
            for (item, title, directors, cast, plot) in [
                (first, "First edition", " , \t, \u{1} ", " , , ", None),
                (second, "Second edition", "  Ana Ruiz, , Inés Martín  ", "Luz Díaz", Some("Second synopsis")),
            ] {
                item.title = title.into();
                movie_properties(item).details = Some(VideoStreamDetailProperties {
                    director: Some(directors.into()),
                    cast: Some(cast.into()),
                    plot: plot.map(Into::into),
                    ..Default::default()
                });
            }
        },
    )
    .await;
    add_viewer_with_vod_bouquet(&fix, "bob", r#"[{"id":2,"name":"Previews"}]"#);
    add_viewer_without_matching_vod(&fix, "carol");

    let start = start.format("%Y%m%d%H%M%S +0000").to_string();
    let stop = stop.format("%Y%m%d%H%M%S +0000").to_string();
    let second_credits = Credits {
        entries: vec![
            Credit::Director("Ana Ruiz".into()),
            Credit::Director("Inés Martín".into()),
            Credit::Actor { name: "Luz Díaz".into(), role: None },
        ],
    };
    for (viewer, title, synopsis, credits) in [
        ("alice", "First edition", None, None),
        ("carol", "Schedule title", Some("Broadcast synopsis"), None),
        ("bob", "Second edition", Some("Second synopsis"), Some(second_credits)),
    ] {
        let xml = guide_xml(&fix, viewer, "xtream").await;
        let view: Guide = quick_xml::de::from_str(&xml).unwrap();
        let [row] = view.programme.as_slice() else { panic!("{viewer} must see exactly one airing") };
        assert_eq!((row.channel.as_str(), &row.start, &row.stop), ("f1.calendar", &start, &stop), "{viewer}");
        assert_eq!(row.archive, None, "{viewer}");
        assert_eq!(row.title, [title], "{viewer}");
        assert_eq!(row.desc.as_deref(), synopsis, "{viewer}");
        assert_eq!(row.credits, credits, "{viewer}: credits for {title}");
        if credits.is_some() {
            let credits = xml.find("<credits>").unwrap();
            let category = xml.find("<category>").unwrap();
            assert!(
                xml.find("</desc>").unwrap() < credits
                    && credits < category
                    && category < xml.find("<episode-num ").unwrap(),
                "XMLTV child order"
            );
        }
    }
}

#[tokio::test]
async fn catalog_movie_metadata_uses_only_the_selected_editions_cast_without_requiring_a_director() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, [_, first, second], inputs, channel| {
        configure_metadata_only(target, channel);
        channel.programmes[0].title = Some("Schedule title".into());
        add_second_edition(second, inputs);
        for (item, title, director, cast) in [
            (first, "First edition", Some("Ana Ruiz"), None),
            (second, "Second edition", None, Some("  Luz & Mar (Jr.), , \u{1}, Inés Martín  ")),
        ] {
            item.title = title.into();
            movie_properties(item).details = Some(VideoStreamDetailProperties {
                director: director.map(Into::into),
                cast: cast.map(Into::into),
                // A cast override can clear or replace `cast` without changing the provider's `actors`.
                actors: Some("Provider list".into()),
                ..Default::default()
            });
        }
    })
    .await;
    add_viewer_with_vod_bouquet(&fix, "bob", r#"[{"id":2,"name":"Previews"}]"#);
    add_viewer_without_matching_vod(&fix, "carol");

    let director = Credits { entries: vec![Credit::Director("Ana Ruiz".into())] };
    let cast = Credits {
        entries: vec![
            Credit::Actor { name: "Luz & Mar (Jr.)".into(), role: None },
            Credit::Actor { name: "Inés Martín".into(), role: None },
        ],
    };
    for (viewer, title, credits) in [
        ("alice", "First edition", Some(director)),
        ("bob", "Second edition", Some(cast)),
        ("carol", "Schedule title", None),
    ] {
        let view = guide(&fix, viewer, "xtream").await;
        let [row] = view.programme.as_slice() else { panic!("expected one airing for {viewer}") };
        assert_eq!(row.title, [title], "{viewer}");
        assert_eq!(row.credits, credits, "{viewer}");
    }
}
