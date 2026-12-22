use crate::{
    library::MediaMetadata,
    media_enrichment::{
        facts::{build_missing_fact_patch, MediaFactPatch, MediaItemFacts},
        parsed_title::supplied_release_year_from_title,
        tmdb::supplied_facts_from_metadata,
    },
};
use shared::model::{SeriesStreamProperties, VideoStreamDetailProperties, VideoStreamProperties};
use std::sync::Arc;

trait FactSource {
    fn current_facts(&self) -> MediaItemFacts;
}

impl FactSource for VideoStreamProperties {
    fn current_facts(&self) -> MediaItemFacts { video_current_facts(self) }
}

impl FactSource for SeriesStreamProperties {
    fn current_facts(&self) -> MediaItemFacts { series_current_facts(self) }
}

fn fact_patch_from_metadata<S: FactSource>(properties: &S, metadata: &MediaMetadata) -> MediaFactPatch {
    build_missing_fact_patch(&properties.current_facts(), &supplied_facts_from_metadata(metadata))
}

fn fact_patch_from_title<S: FactSource>(properties: &S, title: &str) -> Option<(u32, MediaFactPatch)> {
    let current = properties.current_facts();
    let (year, supplied) = supplied_release_year_from_title(current.kind, title)?;
    Some((year, build_missing_fact_patch(&current, &supplied)))
}

fn fact_patch_from_title_candidates<'a, S, I>(properties: &S, titles: I) -> Option<(&'a str, u32, MediaFactPatch)>
where
    S: FactSource,
    I: IntoIterator<Item = &'a str>,
{
    titles.into_iter().filter(|title| !title.is_empty()).find_map(|title| {
        let (year, patch) = fact_patch_from_title(properties, title)?;
        (!patch.is_empty()).then_some((title, year, patch))
    })
}

pub fn distinct_non_empty_title_candidates<'a, I>(titles: I) -> Vec<&'a str>
where
    I: IntoIterator<Item = Option<&'a str>>,
{
    let mut result = Vec::new();
    for title in titles.into_iter().flatten().filter(|title| !title.is_empty()) {
        if !result.contains(&title) {
            result.push(title);
        }
    }
    result
}

pub fn video_fact_patch_from_metadata(properties: &VideoStreamProperties, metadata: &MediaMetadata) -> MediaFactPatch {
    fact_patch_from_metadata(properties, metadata)
}

pub fn video_fact_patch_from_title(properties: &VideoStreamProperties, title: &str) -> Option<(u32, MediaFactPatch)> {
    fact_patch_from_title(properties, title)
}

pub fn video_fact_patch_from_title_candidates<'a, I>(
    properties: &VideoStreamProperties,
    titles: I,
) -> Option<(&'a str, u32, MediaFactPatch)>
where
    I: IntoIterator<Item = &'a str>,
{
    fact_patch_from_title_candidates(properties, titles)
}

pub fn series_fact_patch_from_metadata(
    properties: &SeriesStreamProperties,
    metadata: &MediaMetadata,
) -> MediaFactPatch {
    fact_patch_from_metadata(properties, metadata)
}

pub fn series_fact_patch_from_title(properties: &SeriesStreamProperties, title: &str) -> Option<(u32, MediaFactPatch)> {
    fact_patch_from_title(properties, title)
}

pub fn series_fact_patch_from_title_candidates<'a, I>(
    properties: &SeriesStreamProperties,
    titles: I,
) -> Option<(&'a str, u32, MediaFactPatch)>
where
    I: IntoIterator<Item = &'a str>,
{
    fact_patch_from_title_candidates(properties, titles)
}

pub fn apply_fact_patch_to_video(properties: &mut VideoStreamProperties, patch: &MediaFactPatch) -> bool {
    let mut changed = false;

    // `0` is no TMDB id (the TMDB client treats it as missing).
    if properties.tmdb.is_none_or(|id| id == 0) {
        if let Some(tmdb_id) = patch.tmdb_id {
            properties.tmdb = Some(tmdb_id);
            // A rating of an earlier id does not belong to the new one.
            properties.tmdb_rating = None;
            changed = true;
        }
    }

    if properties.imdb.is_none() {
        if let Some(imdb_id) = patch.imdb_id {
            properties.imdb = Some(imdb_id);
            changed = true;
        }
    }

    if let Some(release_date) = patch.release_date.as_deref() {
        match properties.details.as_mut() {
            Some(details) if details.release_date.is_none() => {
                details.release_date = Some(Arc::<str>::from(release_date));
                changed = true;
            }
            None => {
                properties.details = Some(VideoStreamDetailProperties {
                    release_date: Some(Arc::<str>::from(release_date)),
                    ..VideoStreamDetailProperties::default()
                });
                changed = true;
            }
            Some(_) => {}
        }
    }

    if let Some(tmdb_rating) = patch.tmdb_rating {
        if properties.tmdb_rating != Some(tmdb_rating) {
            properties.tmdb_rating = Some(tmdb_rating);
            changed = true;
        }
    }

    if let Some(genre) = patch.genre.as_deref().filter(|_| properties.filled_genre().is_none()) {
        properties.details.get_or_insert_default().genre = Some(Arc::from(genre));
        changed = true;
    }

    changed
}

pub fn apply_fact_patch_to_series(properties: &mut SeriesStreamProperties, patch: &MediaFactPatch) -> bool {
    let mut changed = false;

    // `0` is no TMDB id (the TMDB client treats it as missing).
    if properties.tmdb.is_none_or(|id| id == 0) {
        if let Some(tmdb_id) = patch.tmdb_id {
            properties.tmdb = Some(tmdb_id);
            // A rating of an earlier id does not belong to the new one.
            properties.tmdb_rating = None;
            changed = true;
        }
    }

    if properties.imdb.is_none() {
        if let Some(imdb_id) = patch.imdb_id {
            properties.imdb = Some(imdb_id);
            changed = true;
        }
    }

    if properties.release_date.is_none() {
        if let Some(release_date) = patch.release_date.as_deref() {
            properties.release_date = Some(Arc::<str>::from(release_date));
            changed = true;
        }
    }

    if let Some(tmdb_rating) = patch.tmdb_rating {
        if properties.tmdb_rating != Some(tmdb_rating) {
            properties.tmdb_rating = Some(tmdb_rating);
            changed = true;
        }
    }

    if let Some(genre) = patch.genre.as_deref().filter(|_| properties.filled_genre().is_none()) {
        properties.genre = Some(Arc::from(genre));
        changed = true;
    }

    changed
}

fn video_current_facts(properties: &VideoStreamProperties) -> MediaItemFacts {
    MediaItemFacts::movie(
        properties.tmdb,
        properties.imdb,
        properties.details.as_ref().and_then(|details| details.release_date.as_ref()).map(Arc::clone),
        properties.details.as_ref().and_then(|details| details.genre.as_ref()).map(Arc::clone),
    )
}

fn series_current_facts(properties: &SeriesStreamProperties) -> MediaItemFacts {
    MediaItemFacts::series(
        properties.tmdb,
        properties.imdb,
        properties.release_date.as_ref().map(Arc::clone),
        properties.genre.as_ref().map(Arc::clone),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn applies_video_patch_without_overwriting_existing_facts() {
        let mut properties = VideoStreamProperties {
            tmdb: Some(603),
            details: Some(VideoStreamDetailProperties {
                release_date: Some("1999-03-31".into()),
                ..VideoStreamDetailProperties::default()
            }),
            ..VideoStreamProperties::default()
        };
        let patch = MediaFactPatch {
            tmdb_id: Some(999),
            imdb_id: None,
            release_date: Some("2000-01-01".to_string()),
            tmdb_rating: None,
            genre: None,
        };

        assert!(!apply_fact_patch_to_video(&mut properties, &patch));
        assert_eq!(properties.tmdb, Some(603));
        assert_eq!(properties.details.as_ref().and_then(|details| details.release_date.as_deref()), Some("1999-03-31"));
    }

    #[test]
    fn builds_video_patch_from_parseable_title() {
        let properties = VideoStreamProperties::default();
        let Some((year, patch)) = video_fact_patch_from_title(&properties, "The Matrix 1999") else {
            panic!("expected title year patch");
        };

        assert_eq!(year, 1999);
        assert_eq!(patch.release_date.as_deref(), Some("1999-01-01"));
    }

    #[test]
    fn builds_video_patch_from_first_parseable_title_candidate() {
        let properties = VideoStreamProperties { tmdb: Some(603), ..VideoStreamProperties::default() };

        let Some((title, year, patch)) =
            video_fact_patch_from_title_candidates(&properties, ["No year", "The Matrix 1999"])
        else {
            panic!("expected fallback title year patch");
        };

        assert_eq!(title, "The Matrix 1999");
        assert_eq!(year, 1999);
        assert_eq!(patch.release_date.as_deref(), Some("1999-01-01"));
        assert!(patch.tmdb_id.is_none());
    }

    #[test]
    fn title_candidates_drop_empty_values_and_preserve_first_distinct_names() {
        let candidates = distinct_non_empty_title_candidates([
            Some(""),
            Some("The Matrix 1999"),
            Some("The Matrix 1999"),
            Some("Matrix 1999"),
        ]);

        assert_eq!(candidates, vec!["The Matrix 1999", "Matrix 1999"]);
    }

    #[test]
    fn video_title_candidates_skip_empty_patches_after_current_facts_are_complete() {
        let properties = VideoStreamProperties {
            tmdb: Some(603),
            details: Some(VideoStreamDetailProperties {
                release_date: Some("1999-03-31".into()),
                ..VideoStreamDetailProperties::default()
            }),
            ..VideoStreamProperties::default()
        };

        assert!(video_fact_patch_from_title_candidates(&properties, ["The Matrix 1999"]).is_none());
    }

    #[test]
    fn applies_video_patch_to_missing_facts() {
        let mut properties = VideoStreamProperties::default();
        let patch = MediaFactPatch {
            tmdb_id: Some(603),
            imdb_id: None,
            release_date: Some("1999-01-01".to_string()),
            tmdb_rating: None,
            genre: None,
        };

        assert!(apply_fact_patch_to_video(&mut properties, &patch));
        assert_eq!(properties.tmdb, Some(603));
        assert_eq!(properties.details.as_ref().and_then(|details| details.release_date.as_deref()), Some("1999-01-01"));
    }

    #[test]
    fn applies_series_patch_without_overwriting_existing_facts() {
        let mut properties = SeriesStreamProperties {
            tmdb: Some(1396),
            release_date: Some("2008-01-20".into()),
            ..SeriesStreamProperties::default()
        };
        let patch = MediaFactPatch {
            tmdb_id: Some(999),
            imdb_id: None,
            release_date: Some("2009-01-01".to_string()),
            tmdb_rating: None,
            genre: None,
        };

        assert!(!apply_fact_patch_to_series(&mut properties, &patch));
        assert_eq!(properties.tmdb, Some(1396));
        assert_eq!(properties.release_date.as_deref(), Some("2008-01-20"));
    }

    #[test]
    fn builds_series_patch_from_parseable_title() {
        let properties = SeriesStreamProperties::default();
        let Some((year, patch)) = series_fact_patch_from_title(&properties, "Breaking Bad 2008") else {
            panic!("expected title year patch");
        };

        assert_eq!(year, 2008);
        assert_eq!(patch.release_date.as_deref(), Some("2008-01-01"));
    }

    #[test]
    fn builds_series_patch_from_first_parseable_title_candidate() {
        let properties = SeriesStreamProperties { tmdb: Some(1396), ..SeriesStreamProperties::default() };

        let Some((title, year, patch)) =
            series_fact_patch_from_title_candidates(&properties, ["No year", "Breaking Bad 2008"])
        else {
            panic!("expected fallback title year patch");
        };

        assert_eq!(title, "Breaking Bad 2008");
        assert_eq!(year, 2008);
        assert_eq!(patch.release_date.as_deref(), Some("2008-01-01"));
        assert!(patch.tmdb_id.is_none());
    }

    #[test]
    fn series_title_candidates_skip_empty_patches_after_current_facts_are_complete() {
        let properties = SeriesStreamProperties {
            tmdb: Some(1396),
            release_date: Some("2008-01-20".into()),
            ..SeriesStreamProperties::default()
        };

        assert!(series_fact_patch_from_title_candidates(&properties, ["Breaking Bad 2008"]).is_none());
    }

    #[test]
    fn applies_imdb_id_from_a_metadata_patch() {
        let mut video = VideoStreamProperties::default();
        let patch = MediaFactPatch {
            genre: None,
            tmdb_id: Some(603),
            imdb_id: Some(133_093),
            release_date: None,
            tmdb_rating: None,
        };
        assert!(apply_fact_patch_to_video(&mut video, &patch));
        assert_eq!(video.imdb, Some(133_093));

        // An existing id is never replaced.
        assert!(!apply_fact_patch_to_video(&mut video, &patch));

        let mut series = SeriesStreamProperties::default();
        assert!(apply_fact_patch_to_series(&mut series, &patch));
        assert_eq!(series.imdb, Some(133_093));
        assert!(!apply_fact_patch_to_series(&mut series, &patch));
    }

    #[test]
    fn metadata_imdb_id_reaches_the_fact_patch() {
        let properties = VideoStreamProperties::default();
        let metadata = crate::library::MediaMetadata::Movie(crate::library::MovieMetadata {
            tmdb_id: Some(603),
            imdb_id: Some("tt0133093".to_string()),
            ..crate::library::MovieMetadata::default()
        });

        let patch = video_fact_patch_from_metadata(&properties, &metadata);

        assert_eq!(patch.imdb_id, Some(133_093));
    }

    #[test]
    fn applies_series_patch_to_missing_facts() {
        let mut properties = SeriesStreamProperties::default();
        let patch = MediaFactPatch {
            tmdb_id: Some(1396),
            imdb_id: None,
            release_date: Some("2008-01-01".to_string()),
            tmdb_rating: None,
            genre: None,
        };

        assert!(apply_fact_patch_to_series(&mut properties, &patch));
        assert_eq!(properties.tmdb, Some(1396));
        assert_eq!(properties.release_date.as_deref(), Some("2008-01-01"));
    }

    #[test]
    fn tmdb_rating_fact_patch_stores_valid_ignores_zero_and_replaces_existing() {
        let mut video = VideoStreamProperties { tmdb: Some(603), ..VideoStreamProperties::default() };
        let initial = crate::library::MediaMetadata::Movie(crate::library::MovieMetadata {
            tmdb_id: Some(603),
            rating: Some(8.2),
            source: crate::library::MetadataSource::Tmdb,
            ..crate::library::MovieMetadata::default()
        });
        let patch = video_fact_patch_from_metadata(&video, &initial);
        assert_eq!(patch.tmdb_rating, Some(8.2));
        assert!(apply_fact_patch_to_video(&mut video, &patch));
        assert_eq!(video.tmdb_rating, Some(8.2));

        // Identical value reports no change.
        assert!(!apply_fact_patch_to_video(&mut video, &patch));

        // Zero rating is ignored and keeps the stored value.
        let zero = crate::library::MediaMetadata::Movie(crate::library::MovieMetadata {
            tmdb_id: Some(603),
            rating: Some(0.0),
            source: crate::library::MetadataSource::Tmdb,
            ..crate::library::MovieMetadata::default()
        });
        let zero_patch = video_fact_patch_from_metadata(&video, &zero);
        assert_eq!(zero_patch.tmdb_rating, None);
        assert!(!apply_fact_patch_to_video(&mut video, &zero_patch));
        assert_eq!(video.tmdb_rating, Some(8.2));

        // Fresh TMDB rating replaces the stored one.
        let fresher = crate::library::MediaMetadata::Movie(crate::library::MovieMetadata {
            tmdb_id: Some(603),
            rating: Some(8.7),
            source: crate::library::MetadataSource::Tmdb,
            ..crate::library::MovieMetadata::default()
        });
        let fresher_patch = video_fact_patch_from_metadata(&video, &fresher);
        assert!(apply_fact_patch_to_video(&mut video, &fresher_patch));
        assert_eq!(video.tmdb_rating, Some(8.7));

        // Non-TMDB source never writes tmdb_rating.
        let mut series = SeriesStreamProperties { tmdb: Some(1396), ..SeriesStreamProperties::default() };
        let nfo = crate::library::MediaMetadata::Series(crate::library::SeriesMetadata {
            tmdb_id: Some(1396),
            rating: Some(9.5),
            source: crate::library::MetadataSource::KodiNfo,
            ..crate::library::SeriesMetadata::default()
        });
        let nfo_patch = series_fact_patch_from_metadata(&series, &nfo);
        assert_eq!(nfo_patch.tmdb_rating, None);
        assert!(!apply_fact_patch_to_series(&mut series, &nfo_patch));
        assert_eq!(series.tmdb_rating, None);

        let tmdb_series = crate::library::MediaMetadata::Series(crate::library::SeriesMetadata {
            tmdb_id: Some(1396),
            rating: Some(9.3),
            source: crate::library::MetadataSource::Tmdb,
            ..crate::library::SeriesMetadata::default()
        });
        let series_patch = series_fact_patch_from_metadata(&series, &tmdb_series);
        assert!(apply_fact_patch_to_series(&mut series, &series_patch));
        assert_eq!(series.tmdb_rating, Some(9.3));
    }

    #[test]
    fn zero_tmdb_id_is_replaced_together_with_its_rating() {
        let mut video = VideoStreamProperties { tmdb: Some(0), ..VideoStreamProperties::default() };
        let patch = MediaFactPatch {
            genre: None,
            tmdb_id: Some(603),
            imdb_id: None,
            release_date: None,
            tmdb_rating: Some(8.2),
        };
        assert!(apply_fact_patch_to_video(&mut video, &patch));
        assert_eq!(video.tmdb, Some(603));
        assert_eq!(video.tmdb_rating, Some(8.2));

        let mut series = SeriesStreamProperties { tmdb: Some(0), ..SeriesStreamProperties::default() };
        let patch = MediaFactPatch {
            genre: None,
            tmdb_id: Some(1396),
            imdb_id: None,
            release_date: None,
            tmdb_rating: Some(9.3),
        };
        assert!(apply_fact_patch_to_series(&mut series, &patch));
        assert_eq!(series.tmdb, Some(1396));
        assert_eq!(series.tmdb_rating, Some(9.3));
    }

    #[test]
    fn new_tmdb_id_without_rating_drops_the_previous_rating() {
        let mut video =
            VideoStreamProperties { tmdb: Some(0), tmdb_rating: Some(8.4), ..VideoStreamProperties::default() };
        let patch =
            MediaFactPatch { genre: None, tmdb_id: Some(603), imdb_id: None, release_date: None, tmdb_rating: None };
        assert!(apply_fact_patch_to_video(&mut video, &patch));
        assert_eq!(video.tmdb, Some(603));
        assert_eq!(video.tmdb_rating, None);

        let mut series = SeriesStreamProperties { tmdb_rating: Some(8.4), ..SeriesStreamProperties::default() };
        let patch =
            MediaFactPatch { genre: None, tmdb_id: Some(1396), imdb_id: None, release_date: None, tmdb_rating: None };
        assert!(apply_fact_patch_to_series(&mut series, &patch));
        assert_eq!(series.tmdb, Some(1396));
        assert_eq!(series.tmdb_rating, None);
    }

    #[test]
    fn applies_genre_patch_to_missing_and_blank_genre_without_overwriting() {
        let patch = MediaFactPatch { genre: Some("Science Fiction, Action".to_string()), ..MediaFactPatch::default() };

        // No details yet: the patch creates them with the genre.
        let mut video = VideoStreamProperties { tmdb: Some(603), ..VideoStreamProperties::default() };
        assert!(apply_fact_patch_to_video(&mut video, &patch));
        assert_eq!(
            video.details.as_ref().and_then(|details| details.genre.as_deref()),
            Some("Science Fiction, Action")
        );
        // A second update with the same patch changes nothing.
        assert!(!apply_fact_patch_to_video(&mut video, &patch));
        assert_eq!(
            video.details.as_ref().and_then(|details| details.genre.as_deref()),
            Some("Science Fiction, Action")
        );

        // Blank genre counts as missing.
        let mut blank = VideoStreamProperties {
            tmdb: Some(603),
            details: Some(VideoStreamDetailProperties {
                genre: Some("  ".into()),
                ..VideoStreamDetailProperties::default()
            }),
            ..VideoStreamProperties::default()
        };
        assert!(apply_fact_patch_to_video(&mut blank, &patch));
        assert_eq!(
            blank.details.as_ref().and_then(|details| details.genre.as_deref()),
            Some("Science Fiction, Action")
        );

        // A present genre is never overwritten.
        let mut present = VideoStreamProperties {
            tmdb: Some(603),
            details: Some(VideoStreamDetailProperties {
                genre: Some("Drama".into()),
                ..VideoStreamDetailProperties::default()
            }),
            ..VideoStreamProperties::default()
        };
        assert!(!apply_fact_patch_to_video(&mut present, &patch));
        assert_eq!(present.details.as_ref().and_then(|details| details.genre.as_deref()), Some("Drama"));

        let series_patch = MediaFactPatch { genre: Some("Drama, Crime".to_string()), ..MediaFactPatch::default() };
        let mut series = SeriesStreamProperties { tmdb: Some(1396), ..SeriesStreamProperties::default() };
        assert!(apply_fact_patch_to_series(&mut series, &series_patch));
        assert_eq!(series.genre.as_deref(), Some("Drama, Crime"));
        assert!(!apply_fact_patch_to_series(&mut series, &series_patch));

        let mut blank_series =
            SeriesStreamProperties { tmdb: Some(1396), genre: Some("".into()), ..SeriesStreamProperties::default() };
        assert!(apply_fact_patch_to_series(&mut blank_series, &series_patch));
        assert_eq!(blank_series.genre.as_deref(), Some("Drama, Crime"));

        series.genre = Some("Comedy".into());
        assert!(!apply_fact_patch_to_series(&mut series, &series_patch));
        assert_eq!(series.genre.as_deref(), Some("Comedy"));
    }

    #[test]
    fn genre_from_tmdb_metadata_reaches_the_patches_and_no_genre_at_tmdb_changes_nothing() {
        let video = VideoStreamProperties { tmdb: Some(603), ..VideoStreamProperties::default() };
        let movie = crate::library::MediaMetadata::Movie(crate::library::MovieMetadata {
            tmdb_id: Some(603),
            genres: Some(vec!["Science Fiction".to_string(), "Action".to_string()]),
            source: crate::library::MetadataSource::Tmdb,
            ..crate::library::MovieMetadata::default()
        });
        let patch = video_fact_patch_from_metadata(&video, &movie);
        assert_eq!(patch.genre.as_deref(), Some("Science Fiction, Action"));

        let series = SeriesStreamProperties { tmdb: Some(1396), ..SeriesStreamProperties::default() };
        let show = crate::library::MediaMetadata::Series(crate::library::SeriesMetadata {
            tmdb_id: Some(1396),
            genres: Some(vec!["Drama".to_string(), "Crime".to_string()]),
            source: crate::library::MetadataSource::Tmdb,
            ..crate::library::SeriesMetadata::default()
        });
        let patch = series_fact_patch_from_metadata(&series, &show);
        assert_eq!(patch.genre.as_deref(), Some("Drama, Crime"));

        // No genre at TMDB: the patch stays empty and applying it reports no change.
        let no_genre = crate::library::MediaMetadata::Movie(crate::library::MovieMetadata {
            tmdb_id: Some(603),
            source: crate::library::MetadataSource::Tmdb,
            ..crate::library::MovieMetadata::default()
        });
        let empty_patch = video_fact_patch_from_metadata(&video, &no_genre);
        assert_eq!(empty_patch.genre, None);
        assert!(empty_patch.is_empty());
        let mut unchanged = video.clone();
        assert!(!apply_fact_patch_to_video(&mut unchanged, &empty_patch));
    }
}
