use crate::{
    MediaServerCatalogClient, MediaServerEpisode, MediaServerError, MediaServerErrorKind, MediaServerLibrary,
    MediaServerMovie, MediaServerPage, MediaServerPageRequest, MediaServerSeason, MediaServerSeries,
};
use shared::{
    model::{MediaServerCollectionGroupDto, MediaServerLibraryKind},
    utils::Internable,
};
use std::{collections::HashMap, future::Future, sync::Arc, time::Duration};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct MediaServerCatalogRefreshPolicy {
    pub page_size: usize,
    pub request_delay_ms: u64,
}

impl Default for MediaServerCatalogRefreshPolicy {
    fn default() -> Self { Self { page_size: 100, request_delay_ms: 0 } }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MediaServerCatalogSnapshot {
    pub libraries: Vec<MediaServerLibrary>,
    pub movies: Vec<MediaServerMovie>,
    pub series: Vec<MediaServerSeries>,
    pub seasons: Vec<MediaServerSeason>,
    pub episodes: Vec<MediaServerEpisode>,
    pub unsupported_libraries: Vec<MediaServerLibrary>,
    /// Playlist groups of titles that do not go to the group of their library, by item id.
    pub item_groups: HashMap<Arc<str>, Arc<str>>,
}

impl MediaServerCatalogSnapshot {
    pub fn item_count(&self) -> usize {
        self.movies.len() + self.series.len() + self.seasons.len() + self.episodes.len()
    }
}

pub async fn refresh_media_server_catalog_complete_before_publish<C>(
    client: &C,
    policy: MediaServerCatalogRefreshPolicy,
    collection_groups: &[MediaServerCollectionGroupDto],
) -> Result<MediaServerCatalogSnapshot, MediaServerError>
where
    C: MediaServerCatalogClient,
{
    if policy.page_size == 0 {
        return Err(MediaServerError::new(MediaServerErrorKind::MediaServerCatalogIncomplete)
            .detail("media server catalog page_size must be greater than zero"));
    }

    let _server = client.discover().await?;
    let libraries = client.list_libraries().await?;
    let mut snapshot =
        MediaServerCatalogSnapshot { libraries: libraries.clone(), ..MediaServerCatalogSnapshot::default() };

    for library in &libraries {
        let library_ref = &library.reference;
        match library.kind {
            MediaServerLibraryKind::Movies => {
                snapshot
                    .movies
                    .extend(all_pages("movies", policy, |page| client.list_movies(library_ref, page)).await?);
            }
            MediaServerLibraryKind::TvShows => {
                snapshot
                    .series
                    .extend(all_pages("series", policy, |page| client.list_series(library_ref, page)).await?);
                snapshot
                    .seasons
                    .extend(all_pages("seasons", policy, |page| client.list_seasons(library_ref, page)).await?);
                snapshot
                    .episodes
                    .extend(all_pages("episodes", policy, |page| client.list_episodes(library_ref, page)).await?);
            }
            MediaServerLibraryKind::Unsupported => snapshot.unsupported_libraries.push(library.clone()),
        }
    }
    if !collection_groups.is_empty() {
        snapshot.item_groups = read_item_groups(client, &libraries, policy, collection_groups).await?;
    }

    client.post_process_catalog(&mut snapshot);
    Ok(snapshot)
}

/// The group of every movie and series in a collection that a rule matches, by item id.
///
/// The first matching rule names the group of a collection. A title in several collections goes
/// to the one whose rule comes first, then to the one the server lists first.
async fn read_item_groups<C>(
    client: &C,
    libraries: &[MediaServerLibrary],
    policy: MediaServerCatalogRefreshPolicy,
    rules: &[MediaServerCollectionGroupDto],
) -> Result<HashMap<Arc<str>, Arc<str>>, MediaServerError>
where
    C: MediaServerCatalogClient,
{
    let mut matched: Vec<(usize, Arc<str>, Arc<str>)> = Vec::new();
    let sources = libraries.iter().filter(|library| library.kind != MediaServerLibraryKind::Unsupported);
    let limit = if client.collections_span_libraries() { 1 } else { usize::MAX };
    for library in sources.take(limit) {
        wait_before_next_catalog_page(policy).await;
        let collections =
            all_pages("collections", policy, |page| client.list_collections(&library.reference, page)).await?;
        for collection in collections {
            let rule = rules.iter().enumerate().find_map(|(at, rule)| Some((at, rule.group_for(&collection.title)?)));
            if let Some((at, group)) = rule.filter(|(_, group)| !group.is_empty()) {
                matched.push((at, collection.collection_id, group.intern()));
            }
        }
    }
    matched.sort_by_key(|(rule, _, _)| *rule);

    let mut item_groups = HashMap::new();
    for (_, collection_id, group) in matched {
        wait_before_next_catalog_page(policy).await;
        let members =
            all_pages("collection members", policy, |page| client.list_collection_members(&collection_id, page))
                .await?;
        for item_id in members {
            item_groups.entry(item_id).or_insert_with(|| Arc::clone(&group));
        }
    }
    Ok(item_groups)
}

/// Reads a listing to its end, with the pause of `policy` between two pages.
async fn all_pages<T, F, R>(
    listing: &str,
    policy: MediaServerCatalogRefreshPolicy,
    read: F,
) -> Result<Vec<T>, MediaServerError>
where
    F: Fn(MediaServerPageRequest) -> R,
    R: Future<Output = Result<MediaServerPage<T>, MediaServerError>>,
{
    let mut items = Vec::new();
    let mut request = MediaServerPageRequest::new(0, policy.page_size);
    loop {
        let page = read(request).await?;
        validate_page_progress(listing, &page)?;
        let next_request = page.next_request();
        items.extend(page.items);
        let Some(next) = next_request else { return Ok(items) };
        wait_before_next_catalog_page(policy).await;
        request = next;
    }
}

async fn wait_before_next_catalog_page(policy: MediaServerCatalogRefreshPolicy) {
    if policy.request_delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(policy.request_delay_ms)).await;
    }
}

fn validate_page_progress<T>(listing: &str, page: &MediaServerPage<T>) -> Result<(), MediaServerError> {
    if page.cursor_advanced() || page.total.is_none_or(|total| page.request.start >= total) {
        return Ok(());
    }
    Err(MediaServerError::new(MediaServerErrorKind::MediaServerCatalogPageStalled)
        .detail(format!("media server listing of {listing} stalled at start {}", page.request.start)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        MediaServerCollection, MediaServerDescriptiveFacts, MediaServerImageRef, MediaServerKind,
        MediaServerLibraryRef, MediaServerProviderIdHint, MediaServerSeason, MediaServerSeries, MediaServerStatus,
        MediaServerStreamRef, MediaServerStreamResponse,
    };
    use bytes::Bytes;
    use futures::{stream, StreamExt};
    use reqwest::{header::HeaderMap, StatusCode};
    use std::{
        sync::{Arc, Mutex},
        time::Instant,
    };

    #[derive(Default)]
    struct MockMediaServerCatalogClient {
        movie_pages: Mutex<Vec<Result<MediaServerPage<MediaServerMovie>, MediaServerError>>>,
        movie_call_times: Mutex<Vec<Instant>>,
        series_pages: Mutex<Vec<Result<MediaServerPage<MediaServerSeries>, MediaServerError>>>,
        season_pages: Mutex<Vec<Result<MediaServerPage<MediaServerSeason>, MediaServerError>>>,
        episode_pages: Mutex<Vec<Result<MediaServerPage<MediaServerEpisode>, MediaServerError>>>,
        libraries: Vec<MediaServerLibrary>,
        collections: Vec<(&'static str, &'static str, Vec<&'static str>)>,
        span_libraries: bool,
        collection_listings: Mutex<Vec<String>>,
    }

    impl MockMediaServerCatalogClient {
        fn with_libraries(libraries: Vec<MediaServerLibrary>) -> Self { Self { libraries, ..Self::default() } }
    }

    impl MediaServerCatalogClient for MockMediaServerCatalogClient {
        fn discover(&self) -> impl std::future::Future<Output = Result<MediaServerStatus, MediaServerError>> {
            std::future::ready(Ok(MediaServerStatus {
                kind: MediaServerKind::Emby,
                server_id: "server-redacted".into(),
                display_name: None,
                version: None,
                owned: None,
            }))
        }

        fn list_libraries(
            &self,
        ) -> impl std::future::Future<Output = Result<Vec<MediaServerLibrary>, MediaServerError>> {
            std::future::ready(Ok(self.libraries.clone()))
        }

        fn list_available_libraries(
            &self,
        ) -> impl std::future::Future<Output = Result<Vec<MediaServerLibrary>, MediaServerError>> {
            std::future::ready(Ok(self.libraries.clone()))
        }

        fn list_movies(
            &self,
            _library: &MediaServerLibraryRef,
            _page: MediaServerPageRequest,
        ) -> impl std::future::Future<Output = Result<MediaServerPage<MediaServerMovie>, MediaServerError>> {
            self.movie_call_times.lock().expect("lock").push(Instant::now());
            std::future::ready(self.movie_pages.lock().expect("lock").remove(0))
        }

        fn list_series(
            &self,
            _library: &MediaServerLibraryRef,
            _page: MediaServerPageRequest,
        ) -> impl std::future::Future<Output = Result<MediaServerPage<MediaServerSeries>, MediaServerError>> {
            std::future::ready(self.series_pages.lock().expect("lock").remove(0))
        }

        fn list_seasons(
            &self,
            _library: &MediaServerLibraryRef,
            _page: MediaServerPageRequest,
        ) -> impl std::future::Future<Output = Result<MediaServerPage<MediaServerSeason>, MediaServerError>> {
            std::future::ready(self.season_pages.lock().expect("lock").remove(0))
        }

        fn list_episodes(
            &self,
            _library: &MediaServerLibraryRef,
            _page: MediaServerPageRequest,
        ) -> impl std::future::Future<Output = Result<MediaServerPage<MediaServerEpisode>, MediaServerError>> {
            std::future::ready(self.episode_pages.lock().expect("lock").remove(0))
        }

        fn list_collections(
            &self,
            library: &MediaServerLibraryRef,
            page: MediaServerPageRequest,
        ) -> impl std::future::Future<Output = Result<MediaServerPage<MediaServerCollection>, MediaServerError>>
        {
            self.collection_listings.lock().expect("lock").push(library.library_id.to_string());
            let one = self.collections.iter().skip(page.start).take(page.limit).map(|(id, title, _)| {
                MediaServerCollection { collection_id: Arc::from(*id), title: Arc::from(*title) }
            });
            std::future::ready(Ok(MediaServerPage::new(page, Some(self.collections.len()), one.collect())))
        }

        fn collections_span_libraries(&self) -> bool { self.span_libraries }

        fn list_collection_members(
            &self,
            collection_id: &str,
            page: MediaServerPageRequest,
        ) -> impl std::future::Future<Output = Result<MediaServerPage<Arc<str>>, MediaServerError>> {
            let (_, _, members) =
                self.collections.iter().find(|(id, _, _)| *id == collection_id).expect("known collection");
            let ids = members.iter().skip(page.start).take(page.limit).map(|id| Arc::from(*id)).collect();
            std::future::ready(Ok(MediaServerPage::new(page, Some(members.len()), ids)))
        }

        fn open_stream(
            &self,
            _stream_ref: &MediaServerStreamRef,
            _range: Option<&str>,
        ) -> impl std::future::Future<Output = Result<crate::MediaServerStreamResponse, MediaServerError>> {
            std::future::ready(Ok(empty_stream_response()))
        }

        fn open_image(
            &self,
            _image_ref: &MediaServerImageRef,
        ) -> impl std::future::Future<Output = Result<MediaServerStreamResponse, MediaServerError>> {
            std::future::ready(Ok(empty_stream_response()))
        }
    }

    fn empty_stream_response() -> MediaServerStreamResponse {
        MediaServerStreamResponse {
            status: StatusCode::OK,
            headers: HeaderMap::new(),
            body: stream::once(async { Ok::<Bytes, MediaServerError>(Bytes::new()) }).boxed(),
        }
    }

    fn movie_library() -> MediaServerLibrary {
        MediaServerLibrary {
            reference: MediaServerLibraryRef {
                input_name: "media_server".into(),
                server_id: "server".into(),
                library_id: "movies".into(),
            },
            name: "Movies".into(),
            kind: MediaServerLibraryKind::Movies,
        }
    }

    fn tv_library() -> MediaServerLibrary {
        MediaServerLibrary {
            reference: MediaServerLibraryRef {
                input_name: "media_server".into(),
                server_id: "server".into(),
                library_id: "shows".into(),
            },
            name: "Shows".into(),
            kind: MediaServerLibraryKind::TvShows,
        }
    }

    fn unsupported_library() -> MediaServerLibrary {
        MediaServerLibrary { kind: MediaServerLibraryKind::Unsupported, name: "Music".into(), ..movie_library() }
    }

    fn movie(id: &str) -> MediaServerMovie {
        MediaServerMovie {
            input_name: "media_server".into(),
            server_id: "server".into(),
            library_id: "movies".into(),
            item_id: Arc::<str>::from(id),
            title: Arc::<str>::from("Movie Redacted"),
            year: None,
            release_date: None,
            source_version_hint: None,
            provider_hints: Vec::<MediaServerProviderIdHint>::new(),
            descriptive_facts: None,
            technical_facts: None,
            stream_ref: None,
            image_ref: None,
            backdrop_refs: Vec::new(),
        }
    }

    fn series(id: &str) -> MediaServerSeries {
        MediaServerSeries {
            input_name: "media_server".into(),
            server_id: "server".into(),
            library_id: "shows".into(),
            item_id: Arc::<str>::from(id),
            title: "Show Redacted".into(),
            year: Some(2024),
            release_date: None,
            source_version_hint: Some("series-updated".into()),
            provider_hints: vec![MediaServerProviderIdHint { namespace: "tmdb".into(), value: "123".into() }],
            descriptive_facts: Some(MediaServerDescriptiveFacts {
                summary: Some("series summary".into()),
                genres: vec!["Drama".into()],
                ..MediaServerDescriptiveFacts::default()
            }),
            child_count: Some(1),
            episode_count: Some(2),
            image_ref: None,
            backdrop_refs: Vec::new(),
        }
    }

    fn season(id: &str) -> MediaServerSeason {
        MediaServerSeason {
            input_name: "media_server".into(),
            server_id: "server".into(),
            library_id: "shows".into(),
            item_id: Arc::<str>::from(id),
            series_id: Some("series".into()),
            series_title: Some("Show Redacted".into()),
            title: "Season 1".into(),
            season: Some(1),
            year: None,
            release_date: Some("2024-01-01".into()),
            source_version_hint: None,
            provider_hints: Vec::new(),
            descriptive_facts: Some(MediaServerDescriptiveFacts {
                summary: Some("season summary".into()),
                ..MediaServerDescriptiveFacts::default()
            }),
            episode_count: Some(2),
            image_ref: None,
        }
    }

    fn episode(id: &str) -> MediaServerEpisode {
        MediaServerEpisode {
            input_name: "media_server".into(),
            server_id: "server".into(),
            library_id: "shows".into(),
            item_id: Arc::<str>::from(id),
            season_id: None,
            series_id: Some("series".into()),
            series_title: Some("Show Redacted".into()),
            title: "Episode Redacted".into(),
            season: Some(1),
            episode: Some(1),
            release_date: None,
            source_version_hint: None,
            provider_hints: Vec::new(),
            descriptive_facts: None,
            technical_facts: None,
            stream_ref: None,
            image_ref: None,
        }
    }

    #[tokio::test]
    async fn refresh_waits_configured_delay_between_catalog_pages() {
        let client = MockMediaServerCatalogClient::with_libraries(vec![movie_library()]);
        client.movie_pages.lock().expect("lock").extend([
            Ok(MediaServerPage::new(MediaServerPageRequest::new(0, 1), Some(2), vec![movie("movie-1")])),
            Ok(MediaServerPage::new(MediaServerPageRequest::new(1, 1), Some(2), vec![movie("movie-2")])),
        ]);

        let snapshot = refresh_media_server_catalog_complete_before_publish(
            &client,
            MediaServerCatalogRefreshPolicy { page_size: 1, request_delay_ms: 20 },
            &[],
        )
        .await
        .expect("catalog refresh succeeds");

        let call_times = client.movie_call_times.lock().expect("lock");
        assert_eq!(snapshot.movies.len(), 2);
        assert_eq!(call_times.len(), 2);
        assert!(call_times[1].duration_since(call_times[0]).as_millis() >= 15);
    }

    #[tokio::test]
    async fn stalled_page_returns_stable_failure() {
        let client = MockMediaServerCatalogClient::with_libraries(vec![movie_library()]);
        client.movie_pages.lock().expect("lock").push(Ok(MediaServerPage::new(
            MediaServerPageRequest::new(0, 100),
            Some(1),
            vec![],
        )));

        let error = refresh_media_server_catalog_complete_before_publish(
            &client,
            MediaServerCatalogRefreshPolicy::default(),
            &[],
        )
        .await
        .expect_err("stalled page should fail");

        assert_eq!(error.kind, MediaServerErrorKind::MediaServerCatalogPageStalled);
    }

    #[tokio::test]
    async fn tv_refresh_imports_series_seasons_and_flat_episodes_as_catalog_material() {
        let client = MockMediaServerCatalogClient::with_libraries(vec![tv_library()]);
        client.series_pages.lock().expect("lock").push(Ok(MediaServerPage::new(
            MediaServerPageRequest::new(0, 100),
            Some(1),
            vec![series("series")],
        )));
        client.season_pages.lock().expect("lock").push(Ok(MediaServerPage::new(
            MediaServerPageRequest::new(0, 100),
            Some(1),
            vec![season("season-1")],
        )));
        client.episode_pages.lock().expect("lock").push(Ok(MediaServerPage::new(
            MediaServerPageRequest::new(0, 100),
            Some(1),
            vec![episode("episode-1")],
        )));

        let snapshot = refresh_media_server_catalog_complete_before_publish(
            &client,
            MediaServerCatalogRefreshPolicy::default(),
            &[],
        )
        .await
        .expect("tv catalog should refresh");

        assert_eq!(snapshot.series.len(), 1);
        assert_eq!(snapshot.seasons.len(), 1);
        assert_eq!(snapshot.episodes.len(), 1);
        assert_eq!(snapshot.item_count(), 3);
    }

    #[tokio::test]
    async fn unsupported_library_kind_is_reported_and_not_coerced() {
        let client = MockMediaServerCatalogClient::with_libraries(vec![unsupported_library()]);

        let snapshot = refresh_media_server_catalog_complete_before_publish(
            &client,
            MediaServerCatalogRefreshPolicy::default(),
            &[],
        )
        .await
        .expect("unsupported library should be skipped safely");

        assert_eq!(snapshot.item_count(), 0);
        assert_eq!(snapshot.unsupported_libraries.len(), 1);
    }

    fn rule(pattern: &str, group: Option<&str>) -> MediaServerCollectionGroupDto {
        MediaServerCollectionGroupDto { pattern: pattern.to_string(), group: group.map(str::to_string) }
    }

    async fn item_groups(
        client: &MockMediaServerCatalogClient,
        rules: &[MediaServerCollectionGroupDto],
    ) -> Vec<(String, String)> {
        let policy = MediaServerCatalogRefreshPolicy { page_size: 2, request_delay_ms: 0 };
        let groups = read_item_groups(client, &client.libraries, policy, rules).await.expect("collections are read");
        let mut groups: Vec<_> =
            groups.into_iter().map(|(item, group)| (item.to_string(), group.to_string())).collect();
        groups.sort();
        groups
    }

    fn pairs(expected: &[(&str, &str)]) -> Vec<(String, String)> {
        expected.iter().map(|(item, group)| ((*item).to_string(), (*group).to_string())).collect()
    }

    #[tokio::test]
    async fn the_first_rule_names_the_group_and_wins_for_a_title_in_two_collections() {
        let client = MockMediaServerCatalogClient {
            libraries: vec![movie_library()],
            collections: vec![
                ("1", "Staff Picks", vec!["a", "b", "c"]),
                ("2", "Netflix Movies", vec!["b", "d", "e"]),
                ("3", "Disney Movies", vec!["e", "f"]),
                ("4", "Oscars", vec!["g"]),
            ],
            ..MockMediaServerCatalogClient::default()
        };
        let rules = [rule("^(Netflix|Disney) Movies$", Some("$1")), rule("Picks$", None), rule("^Netflix", Some("No"))];

        assert_eq!(
            item_groups(&client, &rules).await,
            pairs(&[
                ("a", "Staff Picks"),
                ("b", "Netflix"),
                ("c", "Staff Picks"),
                ("d", "Netflix"),
                ("e", "Netflix"),
                ("f", "Disney"),
            ])
        );
    }

    #[tokio::test]
    async fn a_first_rule_without_a_name_keeps_the_library_group() {
        let client = MockMediaServerCatalogClient {
            libraries: vec![movie_library()],
            collections: vec![("1", "Netflix", vec!["a"]), ("2", "Netflix Kids", vec!["b"])],
            ..MockMediaServerCatalogClient::default()
        };
        let rules = [rule("^Netflix( .+)?$", Some("$1")), rule("^Netflix$", Some("Other"))];

        assert_eq!(item_groups(&client, &rules).await, pairs(&[("b", "Kids")]));
    }

    #[tokio::test]
    async fn collections_beside_the_libraries_are_listed_once() {
        for (span_libraries, listed) in [(true, vec!["movies"]), (false, vec!["movies", "shows"])] {
            let client = MockMediaServerCatalogClient {
                libraries: vec![unsupported_library(), movie_library(), tv_library()],
                span_libraries,
                ..MockMediaServerCatalogClient::default()
            };

            assert_eq!(item_groups(&client, &[rule(".", None)]).await, pairs(&[]));
            assert_eq!(*client.collection_listings.lock().expect("lock"), listed);
        }
    }

    #[tokio::test]
    async fn without_rules_the_collections_are_not_read() {
        let client = MockMediaServerCatalogClient::with_libraries(vec![unsupported_library()]);

        let policy = MediaServerCatalogRefreshPolicy::default();
        let snapshot = refresh_media_server_catalog_complete_before_publish(&client, policy, &[]).await.expect("reads");

        assert!(snapshot.item_groups.is_empty());
        assert!(client.collection_listings.lock().expect("lock").is_empty());
    }
}
