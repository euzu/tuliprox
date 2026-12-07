use crate::utils::sanitize_xmltv_text;
use shared::model::{EpgProgramme, StreamProperties, VodMovieIds, XtreamPlaylistItem};
use std::{borrow::Cow, sync::Arc};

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
    tmdb: u32,
}

fn credit_names(value: Option<&str>) -> Vec<String> {
    let Some(value) = value else { return Vec::new() };
    sanitize_xmltv_text(value).split(',').map(str::trim).filter(|name| !name.is_empty()).map(str::to_owned).collect()
}

impl GuideMovieEdition {
    pub fn from_published(item: &XtreamPlaylistItem) -> Option<Self> {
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
        Some(Self { title, original_title, synopsis, directors, cast, tmdb: video.tmdb.filter(|id| *id > 0)? })
    }

    pub fn titles(&self) -> impl Iterator<Item = &str> {
        std::iter::once(self.title.as_ref()).chain(self.original_title.as_deref())
    }

    pub fn synopsis(&self) -> Option<&str> { self.synopsis.as_deref() }

    pub fn directors(&self) -> &[String] { &self.directors }

    pub fn cast(&self) -> &[String] { &self.cast }

    pub fn tmdb(&self) -> u32 { self.tmdb }
}
