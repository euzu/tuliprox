use super::TitleKind;
use crate::{
    error::Error,
    services::{get_base_href, request_get},
};
use log::error;
use shared::{
    model::{CatalogTitleDto, ContinueWatchingItemDto, MeSearchDto, PlayerFavouriteKind, PlayerFavouritesPageDto},
    utils::{concat_path_leading_slash, percent_encode_unreserved},
};
use std::fmt::Write;

/// Continue watching and newest rows ask for one page of twenty.
pub const HOME_ROW_LIMIT: usize = 20;
/// Unified search caps each kind separately; one page of twenty is enough for a row.
pub const HOME_SEARCH_LIMIT: usize = 20;

pub fn continue_path(base_href: &str, limit: usize) -> String {
    format!("{}?limit={limit}", concat_path_leading_slash(base_href, "api/v1/me/shelf/continue"))
}

pub fn favourites_path(base_href: &str, kind: Option<PlayerFavouriteKind>, offset: usize, limit: usize) -> String {
    let mut url = format!(
        "{}?offset={offset}&limit={limit}",
        concat_path_leading_slash(base_href, "api/v1/me/shelf/favourites"),
    );
    if let Some(kind) = kind {
        let _ = write!(url, "&kind={}", kind.as_str());
    }
    url
}

pub fn newest_path(base_href: &str, kind: TitleKind, limit: usize) -> String {
    let segment = match kind {
        TitleKind::Movies => "movies",
        TitleKind::Series => "series",
    };
    format!("{}?limit={limit}", concat_path_leading_slash(base_href, &format!("api/v1/me/catalog/{segment}/newest")))
}

pub fn search_path(base_href: &str, query: &str, limit: usize) -> String {
    format!(
        "{}?q={}&limit={limit}",
        concat_path_leading_slash(base_href, "api/v1/me/search"),
        percent_encode_unreserved(query),
    )
}

/// Reads the home shelves and the unified search of the web player.
#[derive(Debug, Clone)]
pub struct WebHomeService {
    base_href: String,
}

impl Default for WebHomeService {
    fn default() -> Self { Self::new() }
}

impl WebHomeService {
    pub fn new() -> Self { Self { base_href: get_base_href() } }

    pub async fn continue_watching(&self, limit: usize) -> Result<Option<Vec<ContinueWatchingItemDto>>, Error> {
        let url = continue_path(&self.base_href, limit);
        request_get(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn favourites(
        &self,
        kind: Option<PlayerFavouriteKind>,
        offset: usize,
        limit: usize,
    ) -> Result<Option<PlayerFavouritesPageDto>, Error> {
        let url = favourites_path(&self.base_href, kind, offset, limit);
        request_get(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn newest_movies(&self, limit: usize) -> Result<Option<Vec<CatalogTitleDto>>, Error> {
        let url = newest_path(&self.base_href, TitleKind::Movies, limit);
        request_get(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn newest_series(&self, limit: usize) -> Result<Option<Vec<CatalogTitleDto>>, Error> {
        let url = newest_path(&self.base_href, TitleKind::Series, limit);
        request_get(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn search(&self, query: &str, limit: usize) -> Result<Option<MeSearchDto>, Error> {
        let url = search_path(&self.base_href, query, limit);
        request_get(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{continue_path, favourites_path, newest_path, search_path};
    use crate::services::TitleKind;
    use shared::model::PlayerFavouriteKind;

    #[test]
    fn continue_path_carries_the_limit() {
        assert_eq!(continue_path("", 20), "/api/v1/me/shelf/continue?limit=20");
        assert_eq!(continue_path("/tp/", 5), "/tp/api/v1/me/shelf/continue?limit=5");
    }

    #[test]
    fn favourites_path_includes_kind_only_when_given() {
        assert_eq!(favourites_path("", None, 0, 20), "/api/v1/me/shelf/favourites?offset=0&limit=20");
        assert_eq!(
            favourites_path("/tp", Some(PlayerFavouriteKind::Movie), 40, 20),
            "/tp/api/v1/me/shelf/favourites?offset=40&limit=20&kind=movie"
        );
        assert_eq!(
            favourites_path("", Some(PlayerFavouriteKind::Live), 0, 100),
            "/api/v1/me/shelf/favourites?offset=0&limit=100&kind=live"
        );
    }

    #[test]
    fn newest_path_follows_the_catalog_kind() {
        assert_eq!(newest_path("", TitleKind::Movies, 20), "/api/v1/me/catalog/movies/newest?limit=20");
        assert_eq!(newest_path("/tp", TitleKind::Series, 10), "/tp/api/v1/me/catalog/series/newest?limit=10");
    }

    #[test]
    fn search_path_encodes_the_query() {
        assert_eq!(search_path("", "alpha", 20), "/api/v1/me/search?q=alpha&limit=20");
        assert_eq!(search_path("/tp/", "a b&c", 5), "/tp/api/v1/me/search?q=a%20b%26c&limit=5");
    }
}
