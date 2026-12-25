use crate::{
    error::Error,
    services::{get_base_href, request_get},
};
use log::error;
use shared::{
    model::{CatalogDetailsDto, CatalogGroupDto, CatalogSeriesDetailsDto, CatalogTitleDto, CatalogTitlePageDto},
    utils::{concat_path_leading_slash, percent_encode_unreserved},
};
use std::fmt::Write;

/// Catalog section served under `/api/v1/me/catalog`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TitleKind {
    Movies,
    Series,
}

impl TitleKind {
    const fn path_segment(self) -> &'static str {
        match self {
            Self::Movies => "movies",
            Self::Series => "series",
        }
    }
}

fn catalog_base_path(base_href: &str, kind: TitleKind) -> String {
    concat_path_leading_slash(base_href, &format!("api/v1/me/catalog/{}", kind.path_segment()))
}

pub fn catalog_groups_path(base_href: &str, kind: TitleKind) -> String {
    format!("{}/groups", catalog_base_path(base_href, kind))
}

/// Search and order of a catalog page, named like in the request.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CatalogPageFilter<'a> {
    pub group: Option<&'a str>,
    pub search: Option<&'a str>,
    pub field: &'a str,
    pub regex: bool,
    /// `sort` and `order`; `None` for the order of the playlist.
    pub sort: Option<(&'a str, &'a str)>,
}

pub fn catalog_page_path(
    base_href: &str,
    kind: TitleKind,
    filter: CatalogPageFilter<'_>,
    offset: usize,
    limit: usize,
) -> String {
    let CatalogPageFilter { group, search, field, regex, sort } = filter;
    let mut url = format!("{}?offset={offset}&limit={limit}", catalog_base_path(base_href, kind));
    if let Some(group) = group.map(str::trim).filter(|value| !value.is_empty()) {
        let _ = write!(url, "&group={}", percent_encode_unreserved(group));
    }
    if let Some(search) = search.map(str::trim).filter(|value| !value.is_empty()) {
        let _ = write!(url, "&search={}", percent_encode_unreserved(search));
        if !field.is_empty() {
            let _ = write!(url, "&field={field}");
        }
        if regex {
            url.push_str("&regex=true");
        }
    }
    if let Some((sort, order)) = sort {
        let _ = write!(url, "&sort={sort}&order={order}");
    }
    url
}

pub fn catalog_related_path(base_href: &str, kind: TitleKind, virtual_id: u32) -> String {
    format!("{}/{virtual_id}/related", catalog_base_path(base_href, kind))
}

pub fn catalog_details_path(base_href: &str, kind: TitleKind, virtual_id: u32, load: bool) -> String {
    let path = format!("{}/{virtual_id}", catalog_base_path(base_href, kind));
    if load {
        format!("{path}?load=true")
    } else {
        path
    }
}

/// Reads movie and series catalog pages and title details for the web player.
#[derive(Debug, Clone)]
pub struct WebCatalogService {
    base_href: String,
}

impl Default for WebCatalogService {
    fn default() -> Self { Self::new() }
}

impl WebCatalogService {
    pub fn new() -> Self { Self { base_href: get_base_href() } }

    pub async fn get_groups(&self, kind: TitleKind) -> Result<Option<Vec<CatalogGroupDto>>, Error> {
        let url = catalog_groups_path(&self.base_href, kind);
        request_get::<Vec<CatalogGroupDto>>(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn get_titles_page(
        &self,
        kind: TitleKind,
        filter: CatalogPageFilter<'_>,
        offset: usize,
        limit: usize,
    ) -> Result<Option<CatalogTitlePageDto>, Error> {
        let url = catalog_page_path(&self.base_href, kind, filter, offset, limit);
        request_get::<CatalogTitlePageDto>(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn get_related(&self, kind: TitleKind, virtual_id: u32) -> Result<Option<Vec<CatalogTitleDto>>, Error> {
        let url = catalog_related_path(&self.base_href, kind, virtual_id);
        request_get::<Vec<CatalogTitleDto>>(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn get_movie_details(&self, virtual_id: u32, load: bool) -> Result<Option<CatalogDetailsDto>, Error> {
        let url = catalog_details_path(&self.base_href, TitleKind::Movies, virtual_id, load);
        request_get::<CatalogDetailsDto>(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }

    pub async fn get_series_details(
        &self,
        virtual_id: u32,
        load: bool,
    ) -> Result<Option<CatalogSeriesDetailsDto>, Error> {
        let url = catalog_details_path(&self.base_href, TitleKind::Series, virtual_id, load);
        request_get::<CatalogSeriesDetailsDto>(&url, None, None).await.inspect_err(|err| error!("{err}"))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        catalog_details_path, catalog_groups_path, catalog_page_path, catalog_related_path, CatalogPageFilter,
        TitleKind,
    };

    #[test]
    fn groups_path_respects_base_href_and_kind() {
        assert_eq!(catalog_groups_path("", TitleKind::Movies), "/api/v1/me/catalog/movies/groups");
        assert_eq!(catalog_groups_path("/tp", TitleKind::Series), "/tp/api/v1/me/catalog/series/groups");
    }

    #[test]
    fn page_path_names_field_and_order_of_a_search() {
        let filter = CatalogPageFilter {
            search: Some("7.5"),
            field: "rating_gt",
            sort: Some(("year", "desc")),
            ..Default::default()
        };
        assert_eq!(
            catalog_page_path("", TitleKind::Movies, filter, 0, 60),
            "/api/v1/me/catalog/movies?offset=0&limit=60&search=7.5&field=rating_gt&sort=year&order=desc"
        );
        let without_text = CatalogPageFilter { search: None, regex: true, sort: None, ..filter };
        assert_eq!(
            catalog_page_path("", TitleKind::Movies, without_text, 0, 60),
            "/api/v1/me/catalog/movies?offset=0&limit=60"
        );
    }

    #[test]
    fn page_path_percent_encodes_group_and_search_and_skips_blank_filters() {
        assert_eq!(
            catalog_page_path("", TitleKind::Movies, CatalogPageFilter::default(), 0, 60),
            "/api/v1/me/catalog/movies?offset=0&limit=60"
        );
        assert_eq!(
            catalog_page_path(
                "/tp/",
                TitleKind::Series,
                CatalogPageFilter { group: Some("Sci-Fi & Fantasy"), search: Some("space: 2"), ..Default::default() },
                60,
                60
            ),
            "/tp/api/v1/me/catalog/series?offset=60&limit=60&group=Sci-Fi%20%26%20Fantasy&search=space%3A%202"
        );
        assert_eq!(
            catalog_page_path(
                "",
                TitleKind::Movies,
                CatalogPageFilter { group: Some("   "), search: Some(""), ..Default::default() },
                120,
                60
            ),
            "/api/v1/me/catalog/movies?offset=120&limit=60"
        );
    }

    #[test]
    fn related_path_follows_the_catalog_kind() {
        assert_eq!(catalog_related_path("", TitleKind::Movies, 42), "/api/v1/me/catalog/movies/42/related");
        assert_eq!(catalog_related_path("/tp", TitleKind::Series, 99), "/tp/api/v1/me/catalog/series/99/related");
    }

    #[test]
    fn details_path_includes_load_query_only_when_requested() {
        assert_eq!(catalog_details_path("", TitleKind::Movies, 42, false), "/api/v1/me/catalog/movies/42");
        assert_eq!(
            catalog_details_path("/tp", TitleKind::Movies, 42, true),
            "/tp/api/v1/me/catalog/movies/42?load=true"
        );
        assert_eq!(catalog_details_path("", TitleKind::Series, 99, false), "/api/v1/me/catalog/series/99");
        assert_eq!(catalog_details_path("", TitleKind::Series, 99, true), "/api/v1/me/catalog/series/99?load=true");
    }
}
