use super::{
    add_second_edition, add_viewer_with_vod_bouquet, add_viewer_without_matching_vod, guide, Fixture, Guide, Row,
    StatusCode,
};
use crate::model::{ConfigTarget, M3uTargetOutput, MediaServerInputConfig, ReverseProxyConfig, TargetOutput};
use axum::{
    http::{header, HeaderMap, Uri},
    response::IntoResponse,
    Router,
};
use shared::model::{
    EpgChannel, InputType, MediaServerInputConfigDto, PlaylistItemType, ReverseProxyConfigDto, StreamProperties,
    VideoStreamDetailProperties,
};
use std::sync::{mpsc, Arc};

const BROADCAST: &str = "https://1.1.1.1/broadcast.jpg";
const POSTER: &str = "https://8.8.8.8/edition.jpg?cover_key=fixture-only&size=big";

fn broadcast(target: &mut ConfigTarget, channel: &mut EpgChannel) {
    let options = &mut target.options.as_mut().unwrap().epg_output;
    options.vod_catchup.clear();
    options.catalog_movie_metadata.insert(channel.id.to_string());
    channel.programmes[0].title = Some("Broadcast title".into());
    channel.programmes[0].icon = Some(BROADCAST.into());
}

fn airing(view: &Guide) -> &Row {
    let [row] = view.programme.as_slice() else { panic!("expected one airing") };
    row
}

fn images(view: &Guide) -> Vec<(&str, &str)> {
    airing(view).images.iter().map(|image| (image.kind.as_str(), image.url.as_str())).collect()
}

fn icon_and_poster(view: &Guide) -> (Option<&str>, Option<&str>) {
    let row = airing(view);
    let poster = match row.images.as_slice() {
        [] => None,
        [image] if image.kind == "poster" => Some(image.url.as_str()),
        images => panic!("unexpected programme images: {images:?}"),
    };
    (row.icon.as_ref().map(|icon| icon.src.as_str()), poster)
}

fn disable_resource_rewrite(fix: &Fixture) {
    let mut config = (*fix.app.app_config.config.load_full()).clone();
    config.reverse_proxy = Some(ReverseProxyConfig::from(&ReverseProxyConfigDto {
        resource_rewrite_disabled: true,
        ..Default::default()
    }));
    fix.app.app_config.config.store(Arc::new(config));
}

#[tokio::test]
async fn catalog_movie_metadata_writes_only_the_selected_editions_listing_poster() {
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, [_, first, second], inputs, channel| {
        broadcast(target, channel);
        target.output.push(TargetOutput::M3u(M3uTargetOutput::default()));
        channel.programmes[0].is_new = true;
        first.title = "Sparse edition".into();
        add_second_edition(second, inputs);
        second.title = "Illustrated edition".into();
        second.logo = POSTER.into();
        second.logo_small = "https://8.8.4.4/small.jpg".into();
    })
    .await;
    add_viewer_with_vod_bouquet(&fix, "bob", r#"[{"id":2,"name":"Previews"}]"#);
    add_viewer_without_matching_vod(&fix, "carol");

    // Even a Live redirect viewer must not receive the upstream URL when catalogue resources are rewritten.
    let (status, xml) = fix.get("/xmltv.php?username=bob&password=pass&output=xtream").await;
    assert_eq!(status, StatusCode::OK);
    assert!(!xml.contains("8.8.8.8") && !xml.contains("fixture-only"));
    let view: Guide = quick_xml::de::from_str(&xml).unwrap();
    let (icon, poster) = icon_and_poster(&view);
    let src = icon.expect("proxied programme icon");
    assert_eq!(poster, Some(src), "typed poster must reuse the rewritten icon URL");
    let src = url::Url::parse(src).unwrap();
    assert_eq!(src.host_str(), Some("localhost"));
    assert!(src.path().starts_with("/resource/epg/bob/pass/"));
    let programme = xml.split_once("<programme ").unwrap().1.split_once("</programme>").unwrap().0;
    let icon = programme.find("<icon ").unwrap();
    assert!(programme.find("</category>").unwrap() < icon && icon < programme.find("<episode-num ").unwrap());
    assert!(programme.find("<new/>").unwrap() < programme.find("<image ").unwrap());
    assert!(programme.trim_end().ends_with("</image>"), "image belongs at the end of the programme");

    disable_resource_rewrite(&fix);
    for (viewer, output, expected) in [
        ("alice", "xtream", (None, None)),
        ("bob", "xtream", (Some(POSTER), Some(POSTER))),
        ("carol", "xtream", (Some(BROADCAST), None)),
        ("bob", "m3u", (Some(BROADCAST), None)),
    ] {
        let view = guide(&fix, viewer, output).await;
        assert_eq!(icon_and_poster(&view), expected, "{viewer} on {output}");
    }
}

#[tokio::test]
async fn catalog_movie_metadata_serves_local_thumbnails_but_omits_unusable_posters() {
    const THUMB: &str = "/api/v1/library/thumbnail/fixture-film";
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, [_, first, second], inputs, channel| {
        broadcast(target, channel);
        first.title = "Local edition".into();
        first.logo = THUMB.into();
        add_second_edition(second, inputs);
        second.title = "Blocked cover".into();
        second.logo = "http://127.0.0.1/cover.jpg".into();
    })
    .await;
    let view = guide(&fix, "alice", "xtream").await;
    let (icon, poster) = icon_and_poster(&view);
    let src = poster.expect("local thumbnail");
    assert_eq!(icon, Some(src));
    let src = url::Url::parse(src).unwrap();
    assert_eq!((src.host_str(), src.path()), (Some("localhost"), THUMB));
    fix.bouquet("vod", "Previews");
    let view = guide(&fix, "alice", "xtream").await;
    assert_eq!(view.programme[0].title, ["Blocked cover"]);
    assert_eq!(icon_and_poster(&view), (None, None));
}

#[tokio::test]
async fn catalog_movie_metadata_lists_only_backdrops_stored_on_the_visible_edition() {
    const FIRST: &str = "https://8.8.8.8/z.jpg?art_key=fixture-wide&width=1280";
    const SECOND: &str = "https://8.8.4.4/a.jpg";
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, [_, first, second], inputs, channel| {
        broadcast(target, channel);
        target.output.push(TargetOutput::M3u(M3uTargetOutput::default()));
        channel.programmes[0].is_new = true;
        first.title = "Poster only".into();
        first.logo = POSTER.into(); // No details: the Xtream info document would repeat the poster as a backdrop.
        add_second_edition(second, inputs);
        second.title = "Backdrops only".into();
        let Some(StreamProperties::Video(video)) = &mut second.additional_properties else {
            panic!("expected a movie")
        };
        video.details = Some(VideoStreamDetailProperties {
            backdrop_path: Some([FIRST, " ", "http://127.0.0.1/blocked.jpg", FIRST, SECOND].map(Into::into).to_vec()),
            ..Default::default()
        });
    })
    .await;
    add_viewer_with_vod_bouquet(&fix, "bob", r#"[{"id":2,"name":"Previews"}]"#);
    add_viewer_without_matching_vod(&fix, "carol");

    let (status, xml) = fix.get("/xmltv.php?username=bob&password=pass&output=xtream").await;
    assert_eq!(status, StatusCode::OK);
    for private in ["8.8.8.8", "8.8.4.4", "fixture-wide", "127.0.0.1"] {
        assert!(!xml.contains(private), "upstream image information in the guide");
    }
    let view: Guide = quick_xml::de::from_str(&xml).unwrap();
    let row = airing(&view);
    assert!(row.icon.is_none(), "a backdrop is not a poster");
    let [first, second] = row.images.as_slice() else { panic!("expected two usable backdrops: {:?}", row.images) };
    for image in [first, second] {
        assert_eq!(image.kind, "backdrop");
        let url = url::Url::parse(&image.url).unwrap();
        assert_eq!(url.host_str(), Some("localhost"));
        assert!(url.path().starts_with("/resource/epg/bob/pass/"));
    }
    assert_ne!(first.url, second.url);
    assert!(xml.find("<new/>").unwrap() < xml.find("<image ").unwrap());

    disable_resource_rewrite(&fix);
    for (viewer, output, icon, expected) in [
        ("alice", "xtream", Some(POSTER), &[("poster", POSTER)][..]),
        ("bob", "xtream", None, &[("backdrop", FIRST), ("backdrop", SECOND)][..]),
        ("carol", "xtream", Some(BROADCAST), &[][..]),
        ("bob", "m3u", Some(BROADCAST), &[][..]),
    ] {
        let view = guide(&fix, viewer, output).await;
        assert_eq!(airing(&view).icon.as_ref().map(|i| i.src.as_str()), icon, "{viewer} on {output}");
        assert_eq!(images(&view), expected, "{viewer} on {output}");
    }
}

#[tokio::test]
async fn catalog_movie_metadata_plex_artwork_uses_the_published_resource_slot_only_when_opened() {
    const TOKEN: &str = "fixture-plex-token";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let (log, requests) = mpsc::channel();
    let plex = Router::new().fallback(move |uri: Uri, headers: HeaderMap| {
        log.send(uri.path().to_owned()).unwrap();
        let reply = if headers.get("X-Plex-Token").and_then(|v| v.to_str().ok()) == Some(TOKEN) {
            match uri.path() {
                "/identity" => r#"<MediaContainer machineIdentifier="guide-server"/>"#.into_response(),
                "/library/metadata/751/thumb" => {
                    ([(header::CONTENT_TYPE, "image/jpeg")], "poster bytes").into_response()
                }
                "/library/metadata/751/art" => {
                    ([(header::CONTENT_TYPE, "image/jpeg")], "backdrop bytes").into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        } else {
            StatusCode::UNAUTHORIZED.into_response()
        };
        std::future::ready(reply)
    });
    let server = tokio::spawn(async move { axum::serve(listener, plex).await.unwrap() });
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = Fixture::with_config(&[(t, t + 3600, "movie/1356670")], |target, [_, first, _], inputs, channel| {
        broadcast(target, channel);
        first.title = "Plex edition".into();
        first.item_type = PlaylistItemType::Video;
        first.url = "media-server://plex/guide-server/751?part_key=%2Flibrary%2Fparts%2F1%2Fmovie.mp4".into();
        first.logo_small =
            "media-server://image/plex/strong/guide-server/751?image_path=%2Flibrary%2Fmetadata%2F751%2Fthumb".into();
        let Some(StreamProperties::Video(video)) = &mut first.additional_properties else { panic!("expected a movie") };
        video.details = Some(VideoStreamDetailProperties {
            backdrop_path: Some(vec![
                "".into(),
                "media-server://image/plex/strong/guide-server/751?image_path=%2Flibrary%2Fmetadata%2F751%2Fart".into(),
            ]),
            ..Default::default()
        });
        inputs[1].input_type = InputType::Plex;
        inputs[1].url.clone_from(&origin);
        inputs[1].media_server = Some(MediaServerInputConfig::from(&MediaServerInputConfigDto {
            token: Some(TOKEN.into()),
            ..Default::default()
        }));
    })
    .await;
    fix.app.http_clients.default.store(Arc::new(super::super::loopback_client()));
    let films = fix.streams("vod").await;
    let film = films.iter().find(|f| f["name"] == "Plex edition").unwrap();
    let (status, xml) = fix.get("/xmltv.php?username=alice&password=pass&output=xtream").await;
    assert_eq!(status, StatusCode::OK);
    for private in ["media-server://", "guide-server", TOKEN, &origin] {
        assert!(!xml.contains(private), "upstream image information in the guide");
    }
    let view: Guide = quick_xml::de::from_str(&xml).unwrap();
    let row = airing(&view);
    let [poster, backdrop] = row.images.as_slice() else {
        panic!("expected a poster and a backdrop: {:?}", row.images)
    };
    assert_eq!((poster.kind.as_str(), backdrop.kind.as_str()), ("poster", "backdrop"));
    let src = poster.url.as_str();
    assert_eq!(row.icon.as_ref().map(|icon| icon.src.as_str()), Some(src));
    assert_eq!(Some(src), film["stream_icon"].as_str());
    disable_resource_rewrite(&fix);
    assert_eq!(images(&guide(&fix, "alice", "xtream").await), images(&view));
    assert!(requests.try_iter().next().is_none(), "reading the listing and the guide must not contact Plex");
    let url = url::Url::parse(src).unwrap();
    assert_eq!(url.path(), format!("/resource/movie/alice/pass/{}/logo_small", film["stream_id"]));
    assert_eq!(fix.get(url.path()).await, (StatusCode::OK, "poster bytes".into()));
    assert_eq!(requests.try_iter().collect::<Vec<_>>(), ["/identity", "/library/metadata/751/thumb"]);
    let url = url::Url::parse(&backdrop.url).unwrap();
    assert_eq!(url.path(), format!("/resource/movie/alice/pass/{}/nfo_backdrop_path_1", film["stream_id"]));
    assert_eq!(fix.get(url.path()).await, (StatusCode::OK, "backdrop bytes".into()));
    assert_eq!(
        requests.try_iter().filter(|path| path != "/identity").collect::<Vec<_>>(),
        ["/library/metadata/751/art"]
    );
    server.abort();
}
