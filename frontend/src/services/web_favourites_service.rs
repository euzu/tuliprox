use crate::{
    error::{Error, ErrorInfo},
    services::{get_base_href, request_delete_raw, request_get, request_put_raw, RawResponse},
};
use log::error;
use shared::{
    model::{PlayerFavouriteKind, PlayerFavouritesPageDto},
    utils::concat_path_leading_slash,
};
use std::fmt::Write;

pub const FAVOURITES_PAGE_LIMIT: usize = 200;

/// Failure returned when adding or removing a web player favourite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FavouriteWriteError {
    TooManyFavourites,
    Failed,
}

pub fn favourites_page_path(base_href: &str, kind: Option<PlayerFavouriteKind>, offset: usize, limit: usize) -> String {
    let base = concat_path_leading_slash(base_href, "api/v1/me/shelf/favourites");
    let mut url = format!("{base}?offset={offset}&limit={limit}");
    if let Some(kind) = kind {
        let _ = write!(url, "&kind={}", kind.as_str());
    }
    url
}

pub fn favourite_item_path(base_href: &str, kind: PlayerFavouriteKind, virtual_id: u32) -> String {
    let base = concat_path_leading_slash(base_href, "api/v1/me/shelf/favourites");
    format!("{base}/{}/{virtual_id}", kind.as_str())
}

pub fn parse_write_response(response: &RawResponse) -> Result<(), FavouriteWriteError> {
    if (200..300).contains(&response.status) {
        return Ok(());
    }
    if response.status == 409
        && serde_json::from_str::<ErrorInfo>(&response.body).is_ok_and(|info| info.error == "too_many_favourites")
    {
        return Err(FavouriteWriteError::TooManyFavourites);
    }
    Err(FavouriteWriteError::Failed)
}

/// Reads and updates web player favourites under `/api/v1/me/shelf/favourites`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebFavouritesService {
    base_href: String,
}

impl Default for WebFavouritesService {
    fn default() -> Self { Self::new() }
}

impl WebFavouritesService {
    pub fn new() -> Self { Self { base_href: get_base_href() } }

    #[cfg(test)]
    fn with_base(base_href: &str) -> Self { Self { base_href: base_href.to_string() } }

    pub async fn list(
        &self,
        kind: Option<PlayerFavouriteKind>,
        offset: usize,
    ) -> Result<Option<PlayerFavouritesPageDto>, Error> {
        let url = favourites_page_path(&self.base_href, kind, offset, FAVOURITES_PAGE_LIMIT);
        request_get::<PlayerFavouritesPageDto>(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn add(&self, kind: PlayerFavouriteKind, virtual_id: u32) -> Result<(), FavouriteWriteError> {
        let url = favourite_item_path(&self.base_href, kind, virtual_id);
        let response = request_put_raw(&url, ()).await.map_err(|err| {
            error!("{err}");
            FavouriteWriteError::Failed
        })?;
        parse_write_response(&response)
    }

    pub async fn remove(&self, kind: PlayerFavouriteKind, virtual_id: u32) -> Result<(), FavouriteWriteError> {
        let url = favourite_item_path(&self.base_href, kind, virtual_id);
        let response = request_delete_raw(&url).await.map_err(|err| {
            error!("{err}");
            FavouriteWriteError::Failed
        })?;
        parse_write_response(&response)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favourite_paths_respect_base_href_and_optional_kind() {
        let service = WebFavouritesService::with_base("/tp");
        assert_eq!(
            favourites_page_path(&service.base_href, None, 0, FAVOURITES_PAGE_LIMIT),
            "/tp/api/v1/me/shelf/favourites?offset=0&limit=200"
        );
        assert_eq!(
            favourites_page_path("", Some(PlayerFavouriteKind::Live), 200, FAVOURITES_PAGE_LIMIT),
            "/api/v1/me/shelf/favourites?offset=200&limit=200&kind=live"
        );
        assert_eq!(
            favourite_item_path(&service.base_href, PlayerFavouriteKind::Series, 42),
            "/tp/api/v1/me/shelf/favourites/series/42"
        );
    }

    #[test]
    fn parse_write_response_distinguishes_too_many_favourites() {
        assert_eq!(
            parse_write_response(&RawResponse { status: 204, body: String::new(), retry_after_secs: None }),
            Ok(())
        );
        assert_eq!(
            parse_write_response(&RawResponse {
                status: 409,
                body: r#"{"error":"too_many_favourites"}"#.to_string(),
                retry_after_secs: None
            }),
            Err(FavouriteWriteError::TooManyFavourites)
        );
        assert_eq!(
            parse_write_response(&RawResponse {
                status: 404,
                body: r#"{"error":"not_found"}"#.to_string(),
                retry_after_secs: None
            }),
            Err(FavouriteWriteError::Failed)
        );
    }
}
