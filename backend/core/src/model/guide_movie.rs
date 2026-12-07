use crate::utils::sanitize_xmltv_text;
use shared::model::{EpgProgramme, StreamProperties, VodMovieIds, XtreamArtwork, XtreamPlaylistItem};
use std::{borrow::Cow, collections::HashSet, sync::Arc};

/// Crosses the guide/catalogue boundary: this row names a work and these published editions, in order.
/// Neither a replay window nor the viewer's access is part of the link.
#[derive(Clone, Eq, Hash, PartialEq)]
pub struct MovieLink {
    pub tmdb: u32,
    pub editions: VodMovieIds,
}

impl MovieLink {
    pub fn from_programme(row: &EpgProgramme) -> Option<Self> {
        Some(Self { editions: row.vod_movie_ids.clone()?, tmdb: row.tmdb_movie_id()? })
    }
}

/// Editorial facts from one selected catalogue entry. Never constructed from a guide row.
pub struct GuideMovieEdition {
    title: Arc<str>,
    original_title: Option<Arc<str>>,
    synopsis: Option<Arc<str>>,
    directors: Vec<String>,
    cast: Vec<String>,
    release_year: Option<u32>,
    categories: MovieCategories,
    content_rating: Option<Arc<str>>,
    star_rating: Option<(String, u8)>,
    poster: Option<XtreamArtwork>,
    backdrops: Vec<XtreamArtwork>,
    tmdb: u32,
}

/// `Film` identifies the linked work. Only a documentary genre on the edition takes precedence over it.
#[derive(Default)]
struct MovieCategories {
    documentary: bool,
    other_genres: Vec<String>,
}

impl MovieCategories {
    fn from_published_genre(value: Option<&str>) -> Self {
        let mut categories = Self::default();
        let mut seen = HashSet::new();
        for genre in sanitize_xmltv_text(value.unwrap_or_default()).split(',').map(str::trim).filter(|g| !g.is_empty())
        {
            let key = genre.to_lowercase();
            if matches!(key.as_str(), "documental" | "documentary") {
                categories.documentary = true;
            } else if key != "film" && seen.insert(key) {
                categories.other_genres.push(genre.to_owned());
            }
        }
        categories
    }

    fn labels(&self) -> impl Iterator<Item = &str> {
        self.documentary
            .then_some("Documentary")
            .into_iter()
            .chain(["Film"])
            .chain(self.other_genres.iter().map(String::as_str))
    }
}

fn credit_names(value: Option<&str>) -> Vec<String> {
    let Some(value) = value else { return Vec::new() };
    sanitize_xmltv_text(value).split(',').map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned).collect()
}

impl GuideMovieEdition {
    pub fn from_published(item: &XtreamPlaylistItem, replace_rating: bool) -> Option<Self> {
        let StreamProperties::Video(video) = item.additional_properties.as_ref()? else { return None };
        let usable = |value: &Arc<str>| {
            let clean = sanitize_xmltv_text(value);
            (!clean.trim().is_empty()).then(|| match clean {
                Cow::Borrowed(_) => Arc::clone(value),
                Cow::Owned(text) => Arc::from(text),
            })
        };
        let details = video.details.as_ref();
        let original = details.and_then(|d| d.o_name.as_ref()).and_then(usable);
        // Prefer the title published by get_vod_streams (including target overrides). The stored
        // movie name or a genuine original title can still identify an otherwise untitled edition.
        let title = [&item.title, &video.name, &item.name].into_iter().find_map(usable).or_else(|| original.clone())?;
        let original_title = original.filter(|other| other.trim() != title.trim());
        let synopsis = details.and_then(|d| d.plot.as_ref()).and_then(usable);
        let directors = credit_names(details.and_then(|d| d.director.as_deref()));
        // A target can clear or replace `cast` without changing the provider's `actors` field.
        let cast = credit_names(details.and_then(|d| d.cast.as_deref()));
        let categories = MovieCategories::from_published_genre(details.and_then(|d| d.genre.as_deref()));
        Some(Self {
            title,
            original_title,
            synopsis,
            directors,
            cast,
            release_year: video.effective_year(),
            categories,
            // Plex's contentRating also lands in mpaa_rating; the field does not identify a rating system.
            content_rating: details.and_then(|d| d.mpaa_rating.as_ref()).and_then(usable),
            star_rating: video.listing_star_rating(replace_rating),
            poster: item.listing_icon(),
            backdrops: item.movie_backdrops(),
            tmdb: video.tmdb.filter(|id| *id > 0)?,
        })
    }

    pub fn titles(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.title.as_ref()).chain(self.original_title.as_deref())
    }

    pub fn synopsis(&self) -> Option<&str> { self.synopsis.as_deref() }

    pub fn directors(&self) -> &[String] { &self.directors }

    pub fn cast(&self) -> &[String] { &self.cast }

    pub fn release_year(&self) -> Option<u32> { self.release_year }

    pub fn categories(&self) -> impl Iterator<Item = &str> { self.categories.labels() }

    pub fn content_rating(&self) -> Option<&str> { self.content_rating.as_deref() }

    pub fn star_rating(&self) -> Option<(&str, u8)> {
        self.star_rating.as_ref().map(|(value, scale)| (value.as_str(), *scale))
    }

    pub fn poster(&self) -> Option<&XtreamArtwork> { self.poster.as_ref() }

    pub fn backdrops(&self) -> &[XtreamArtwork] { &self.backdrops }

    pub fn tmdb(&self) -> u32 { self.tmdb }
}
