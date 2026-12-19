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
        for genre in catalogue_list(value) {
            let key = genre.to_lowercase();
            if matches!(key.as_str(), "documental" | "documentary") {
                categories.documentary = true;
            } else if key != "film" && seen.insert(key) {
                categories.other_genres.push(genre);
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

fn catalogue_list(value: Option<&str>) -> impl Iterator<Item = String> + '_ {
    value.into_iter().flat_map(|text| text.split(',')).filter_map(|part| {
        let clean = sanitize_xmltv_text(part);
        let text = clean.trim();
        (!text.is_empty()).then(|| text.to_owned())
    })
}

fn usable_text(value: &Arc<str>) -> Option<Arc<str>> {
    let clean = sanitize_xmltv_text(value);
    (!clean.trim().is_empty()).then(|| match clean {
        Cow::Borrowed(_) => Arc::clone(value),
        Cow::Owned(text) => Arc::from(text),
    })
}

impl GuideMovieEdition {
    pub fn from_published(item: &XtreamPlaylistItem, replace_rating: bool) -> Option<Self> {
        let StreamProperties::Video(video) = item.additional_properties.as_ref()? else { return None };
        let tmdb = video.tmdb.filter(|id| *id > 0)?;
        let details = video.details.as_ref();
        let original = details.and_then(|d| d.o_name.as_ref()).and_then(usable_text);
        // Prefer the title published by get_vod_streams (including target overrides). The stored
        // movie name or a genuine original title can still identify an otherwise untitled edition.
        let title =
            [&item.title, &video.name, &item.name].into_iter().find_map(usable_text).or_else(|| original.clone())?;
        Some(Self {
            original_title: original.filter(|other| other.trim() != title.trim()),
            title,
            synopsis: details.and_then(|d| d.plot.as_ref()).and_then(usable_text),
            directors: catalogue_list(details.and_then(|d| d.director.as_deref())).collect(),
            // A target can clear or replace `cast` without changing the provider's `actors` field.
            cast: catalogue_list(details.and_then(|d| d.cast.as_deref())).collect(),
            release_year: video.effective_year(),
            categories: MovieCategories::from_published_genre(details.and_then(|d| d.genre.as_deref())),
            // Plex's contentRating also lands in mpaa_rating; the field does not identify a rating system.
            content_rating: details.and_then(|d| d.mpaa_rating.as_ref()).and_then(usable_text),
            star_rating: video.listing_star_rating(replace_rating),
            poster: item.listing_icon(),
            backdrops: item.movie_backdrops(),
            tmdb,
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

#[cfg(test)]
mod tests {
    use super::*;
    use shared::{
        model::{
            PlaylistItemType, StreamProperties, VideoStreamDetailProperties, VideoStreamProperties, VirtualId,
            XtreamCluster,
        },
        utils::Internable,
    };

    const POSTER_URL: &str = "media-server://image/emby/media_server/server/movie?image_kind=Primary&tag=poster-tag";
    const BACKDROP_0_URL: &str =
        "media-server://image/emby/media_server/server/movie?image_kind=Backdrop&tag=backdrop-0&image_index=0";
    const BACKDROP_1_URL: &str =
        "media-server://image/emby/media_server/server/movie?image_kind=Backdrop&tag=backdrop-1&image_index=1";

    fn movie_item(backdrops: Option<Vec<Arc<str>>>) -> XtreamPlaylistItem {
        XtreamPlaylistItem {
            virtual_id: VirtualId::new(4711),
            provider_id: 0,
            name: "Movie".intern(),
            logo: POSTER_URL.intern(),
            logo_small: "".intern(),
            group: "Movies".intern(),
            title: "Movie".intern(),
            parent_code: "".intern(),
            rec: "".intern(),
            url: "media-server://emby/server/movie".intern(),
            epg_channel_id: None,
            xtream_cluster: XtreamCluster::Video,
            additional_properties: Some(StreamProperties::Video(Box::new(VideoStreamProperties {
                name: "Movie".intern(),
                tmdb: Some(12345),
                stream_icon: POSTER_URL.intern(),
                details: Some(VideoStreamDetailProperties { backdrop_path: backdrops, ..Default::default() }),
                ..Default::default()
            }))),
            item_type: PlaylistItemType::Video,
            category_id: 1,
            input_name: "media_server".intern(),
            channel_no: 1,
            source_ordinal: 0,
            input_stream_id: "media-server:server:movies:movie:movie".intern(),
            upstream_user_agent: None,
            input_url: "".intern(),
        }
    }

    #[test]
    fn edition_exposes_stored_backdrops_in_order_with_their_resource_slots() {
        let item = movie_item(Some(vec![BACKDROP_0_URL.intern(), BACKDROP_1_URL.intern()]));

        let edition = GuideMovieEdition::from_published(&item, false).expect("edition");
        assert_eq!(edition.tmdb(), 12345);
        assert_eq!(edition.poster().map(shared::model::XtreamArtwork::locator), Some(POSTER_URL));

        let backdrops: Vec<(&str, VirtualId, String)> = edition
            .backdrops()
            .iter()
            .map(|backdrop| {
                let (virtual_id, field) = backdrop.resource_slot();
                (backdrop.locator(), virtual_id, field.into_owned())
            })
            .collect();
        assert_eq!(
            backdrops,
            vec![
                (BACKDROP_0_URL, VirtualId::new(4711), "nfo_backdrop_path_0".to_string()),
                (BACKDROP_1_URL, VirtualId::new(4711), "nfo_backdrop_path_1".to_string()),
            ]
        );
    }

    #[test]
    fn edition_without_backdrops_exposes_none() {
        let item = movie_item(None);

        let edition = GuideMovieEdition::from_published(&item, false).expect("edition");

        assert!(edition.backdrops().is_empty());
        assert_eq!(edition.poster().map(shared::model::XtreamArtwork::locator), Some(POSTER_URL));
    }
}
