use crate::{
    MediaServerCatalogClient, MediaServerEpisode, MediaServerError, MediaServerErrorKind, MediaServerGroupAssignment,
    MediaServerLibrary, MediaServerMovie, MediaServerPage, MediaServerPageRequest, MediaServerSeason,
    MediaServerSeries,
};
use shared::model::MediaServerLibraryKind;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaServerCatalogCursor {
    pub library_id: String,
    pub kind: MediaServerLibraryKind,
    pub start: usize,
    pub limit: usize,
    pub total: Option<usize>,
    pub fetched: usize,
}

impl MediaServerCatalogCursor {
    pub fn from_page<T>(library: &MediaServerLibrary, page: &MediaServerPage<T>) -> Self {
        Self {
            library_id: library.reference.library_id.to_string(),
            kind: library.kind,
            start: page.request.start,
            limit: page.request.limit,
            total: page.total,
            fetched: page.upstream_item_count(),
        }
    }

    pub fn is_stalled_before_end(&self) -> bool {
        self.fetched == 0 && self.total.is_some_and(|total| self.start < total)
    }
}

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
    /// Items that leave the group of their library. The first assignment of an item wins.
    pub group_assignments: Vec<MediaServerGroupAssignment>,
}

impl MediaServerCatalogSnapshot {
    pub fn item_count(&self) -> usize {
        self.movies.len() + self.series.len() + self.seasons.len() + self.episodes.len()
    }
}

pub async fn refresh_media_server_catalog_complete_before_publish<C>(
    client: &C,
    policy: MediaServerCatalogRefreshPolicy,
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

    for library in libraries {
        if matches!(library.kind, MediaServerLibraryKind::Movies | MediaServerLibraryKind::TvShows) {
            snapshot.group_assignments.extend(client.list_group_assignments(&library, policy).await?);
        }
        match library.kind {
            MediaServerLibraryKind::Movies => {
                let mut page_request = MediaServerPageRequest::new(0, policy.page_size);
                loop {
                    let page = client.list_movies(&library.reference, page_request).await?;
                    validate_page_progress(&library, &page)?;
                    let next_request = page.next_request();
                    snapshot.movies.extend(page.items);
                    let Some(next) = next_request else { break };
                    wait_before_next_catalog_page(policy).await;
                    page_request = next;
                }
            }
            MediaServerLibraryKind::TvShows => {
                let mut page_request = MediaServerPageRequest::new(0, policy.page_size);
                loop {
                    let page = client.list_series(&library.reference, page_request).await?;
                    validate_page_progress(&library, &page)?;
                    let next_request = page.next_request();
                    snapshot.series.extend(page.items);
                    let Some(next) = next_request else { break };
                    wait_before_next_catalog_page(policy).await;
                    page_request = next;
                }

                let mut page_request = MediaServerPageRequest::new(0, policy.page_size);
                loop {
                    let page = client.list_seasons(&library.reference, page_request).await?;
                    validate_page_progress(&library, &page)?;
                    let next_request = page.next_request();
                    snapshot.seasons.extend(page.items);
                    let Some(next) = next_request else { break };
                    wait_before_next_catalog_page(policy).await;
                    page_request = next;
                }

                let mut page_request = MediaServerPageRequest::new(0, policy.page_size);
                loop {
                    let page = client.list_episodes(&library.reference, page_request).await?;
                    validate_page_progress(&library, &page)?;
                    let next_request = page.next_request();
                    snapshot.episodes.extend(page.items);
                    let Some(next) = next_request else { break };
                    wait_before_next_catalog_page(policy).await;
                    page_request = next;
                }
            }
            MediaServerLibraryKind::Unsupported => snapshot.unsupported_libraries.push(library),
        }
    }

    client.post_process_catalog(&mut snapshot);
    Ok(snapshot)
}

pub(crate) async fn wait_before_next_catalog_page(policy: MediaServerCatalogRefreshPolicy) {
    if policy.request_delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(policy.request_delay_ms)).await;
    }
}

fn validate_page_progress<T>(library: &MediaServerLibrary, page: &MediaServerPage<T>) -> Result<(), MediaServerError> {
    let cursor = MediaServerCatalogCursor::from_page(library, page);
    if cursor.is_stalled_before_end() {
        return Err(MediaServerError::new(MediaServerErrorKind::MediaServerCatalogPageStalled).detail(format!(
            "media server catalog page stalled for library kind {:?} at start {}",
            cursor.kind, cursor.start
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        MediaServerDescriptiveFacts, MediaServerGroupAssignment, MediaServerImageRef, MediaServerKind,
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
        group_assignments: Vec<MediaServerGroupAssignment>,
        group_assignment_calls: Mutex<Vec<Arc<str>>>,
        libraries: Vec<MediaServerLibrary>,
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

        fn list_group_assignments(
            &self,
            library: &MediaServerLibrary,
            _policy: MediaServerCatalogRefreshPolicy,
        ) -> impl std::future::Future<Output = Result<Vec<MediaServerGroupAssignment>, MediaServerError>> {
            self.group_assignment_calls.lock().expect("lock").push(Arc::clone(&library.reference.library_id));
            let assignments = self
                .group_assignments
                .iter()
                .filter(|assignment| assignment.library_id == library.reference.library_id)
                .cloned()
                .collect();
            std::future::ready(Ok(assignments))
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
        )
        .await
        .expect("catalog refresh succeeds");

        let call_times = client.movie_call_times.lock().expect("lock");
        assert_eq!(snapshot.movies.len(), 2);
        assert_eq!(call_times.len(), 2);
        assert!(call_times[1].duration_since(call_times[0]).as_millis() >= 15);
    }

    #[tokio::test]
    async fn refresh_collects_group_assignments_of_movie_and_tv_libraries() {
        let assignment = |library_id: &str, item_id: &str| MediaServerGroupAssignment {
            server_id: "server".into(),
            library_id: library_id.into(),
            item_id: item_id.into(),
            group: "Netflix".into(),
        };
        let client = MockMediaServerCatalogClient {
            group_assignments: vec![assignment("movies", "movie-1"), assignment("shows", "series")],
            ..MockMediaServerCatalogClient::with_libraries(vec![movie_library(), tv_library(), unsupported_library()])
        };
        client.movie_pages.lock().expect("lock").push(Ok(MediaServerPage::new(
            MediaServerPageRequest::new(0, 100),
            Some(1),
            vec![movie("movie-1")],
        )));
        client.series_pages.lock().expect("lock").push(Ok(MediaServerPage::new(
            MediaServerPageRequest::new(0, 100),
            Some(1),
            vec![series("series")],
        )));
        client.season_pages.lock().expect("lock").push(Ok(MediaServerPage::new(
            MediaServerPageRequest::new(0, 100),
            Some(0),
            vec![],
        )));
        client.episode_pages.lock().expect("lock").push(Ok(MediaServerPage::new(
            MediaServerPageRequest::new(0, 100),
            Some(0),
            vec![],
        )));

        let snapshot =
            refresh_media_server_catalog_complete_before_publish(&client, MediaServerCatalogRefreshPolicy::default())
                .await
                .expect("catalog refresh succeeds");

        assert_eq!(snapshot.group_assignments, vec![assignment("movies", "movie-1"), assignment("shows", "series")]);
        // The unsupported library shares the id of the movie library in this fixture and is not asked.
        let calls = client.group_assignment_calls.lock().expect("lock");
        assert_eq!(calls.iter().map(AsRef::as_ref).collect::<Vec<&str>>(), ["movies", "shows"]);
    }

    #[tokio::test]
    async fn stalled_page_returns_stable_failure() {
        let client = MockMediaServerCatalogClient::with_libraries(vec![movie_library()]);
        client.movie_pages.lock().expect("lock").push(Ok(MediaServerPage::new(
            MediaServerPageRequest::new(0, 100),
            Some(1),
            vec![],
        )));

        let error =
            refresh_media_server_catalog_complete_before_publish(&client, MediaServerCatalogRefreshPolicy::default())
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

        let snapshot =
            refresh_media_server_catalog_complete_before_publish(&client, MediaServerCatalogRefreshPolicy::default())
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

        let snapshot =
            refresh_media_server_catalog_complete_before_publish(&client, MediaServerCatalogRefreshPolicy::default())
                .await
                .expect("unsupported library should be skipped safely");

        assert_eq!(snapshot.item_count(), 0);
        assert_eq!(snapshot.unsupported_libraries.len(), 1);
    }
}
