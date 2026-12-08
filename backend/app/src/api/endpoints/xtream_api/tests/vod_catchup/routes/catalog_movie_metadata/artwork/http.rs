use super::{broadcast, guide, movie_properties, Fixture};
use axum::{
    http::{HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Redirect},
    Router,
};
use shared::model::{InputFetchMethod, InputType, PlaylistItemType};
use std::sync::{mpsc, Arc};

#[tokio::test]
async fn catalog_movie_metadata_opens_http_artwork_with_only_its_own_origin_headers() {
    const POSTER: &str = "http://10.23.0.1/poster.jpg";
    const BACKDROP: &str = "http://10.23.0.2/wide.jpg";
    const KEY: &str = "fixture-movie-key";
    let t = chrono::Utc::now().timestamp() + 86_400;
    let fix = Fixture::with_config(
        &[(t, t + 3600, "movie/1356670"), (t + 3600, t + 7200, "movie/99")],
        |target, [_, movie, _], inputs, channel| {
            broadcast(target, channel);
            inputs[0].url = "http://10.23.0.1/live".to_owned();
            inputs[0].headers.insert("x-api-key".to_owned(), "other-input".to_owned());
            inputs[1].input_type = InputType::Xtream;
            inputs[1].url = "http://10.23.0.1/catalogue".to_owned();
            inputs[1].method = InputFetchMethod::POST;
            inputs[1].headers.insert("x-api-key".to_owned(), KEY.to_owned());
            movie.item_type = PlaylistItemType::Video;
            movie.url = "http://10.23.0.1/movie.mp4".into();
            movie.logo = POSTER.into();
            movie_properties(movie).details.get_or_insert_with(Default::default).backdrop_path =
                Some(vec![BACKDROP.into()]);
            channel.programmes[1].title = Some("Broadcast".into());
            channel.programmes[1].icon = Some("http://10.23.0.1/broadcast.jpg".into());
        },
    )
    .await;

    // Both resource clients use the local HTTP fixture. The guide still classifies the actual image origins.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy = reqwest::Proxy::http(format!("http://{}", listener.local_addr().unwrap())).unwrap();
    let client =
        Arc::new(reqwest::Client::builder().proxy(proxy).redirect(reqwest::redirect::Policy::none()).build().unwrap());
    fix.app.http_clients.resource_public_no_redirect.store(Arc::clone(&client));
    fix.app.http_clients.resource_no_redirect.store(client);
    let (sent, received) = mpsc::channel();
    let upstream = Router::new().fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
        let key = headers.get("x-api-key").and_then(|v| v.to_str().ok());
        sent.send((uri.path().to_owned(), key.map(str::to_owned))).unwrap();
        let response = match (method, uri.path(), key) {
            (Method::GET, "/poster.jpg", Some(KEY)) => {
                Redirect::temporary("http://10.23.0.2/cover.jpg").into_response()
            }
            (Method::GET, "/cover.jpg", None) => "poster bytes".into_response(),
            (Method::GET, "/wide.jpg", None) => "backdrop bytes".into_response(),
            (Method::GET, "/broadcast.jpg", None) => "broadcast bytes".into_response(),
            _ => StatusCode::UNAUTHORIZED.into_response(),
        };
        std::future::ready(response)
    });
    let server = tokio::spawn(async move { axum::serve(listener, upstream).await.unwrap() });

    let view = guide(&fix, "alice", "xtream").await;
    let [movie, broadcast] = view.programme.as_slice() else { panic!("expected both airings") };
    let [poster, backdrop] = movie.images.as_slice() else { panic!("expected catalogue artwork") };
    assert!(received.try_iter().next().is_none(), "requesting the guide must not fetch the images");
    for (url, bytes) in [
        (&poster.url, "poster bytes"),
        (&backdrop.url, "backdrop bytes"),
        (&broadcast.icon.as_ref().unwrap().src, "broadcast bytes"),
    ] {
        let url = url::Url::parse(url).unwrap();
        assert_eq!(url.host_str(), Some("localhost"));
        assert!(url.path().starts_with("/resource/epg/alice/pass/"));
        assert_eq!(fix.get(url.path()).await, (StatusCode::OK, bytes.to_owned()));
    }
    let requests: Vec<_> = received.try_iter().collect();
    assert_eq!(
        requests,
        [
            ("/poster.jpg".into(), Some(KEY.into())),
            ("/cover.jpg".into(), None),
            ("/wide.jpg".into(), None),
            ("/broadcast.jpg".into(), None)
        ]
    );
    fix.bouquet("vod", "Previews");
    assert_eq!(fix.get(url::Url::parse(&poster.url).unwrap().path()).await.0, StatusCode::NOT_FOUND);
    assert!(received.try_iter().next().is_none(), "a now-hidden edition must not use the input");
    server.abort();
}
