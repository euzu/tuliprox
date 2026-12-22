use crate::{
    library::{MediaMetadata, MetadataSource},
    media_enrichment::facts::{MediaItemKind, SuppliedMediaFacts},
};
use shared::utils::parse_imdb_id;

pub fn supplied_facts_from_metadata(metadata: &MediaMetadata) -> SuppliedMediaFacts {
    let kind = if metadata.is_movie() { MediaItemKind::Movie } else { MediaItemKind::Series };
    let imdb_id = metadata.imdb_id().and_then(parse_imdb_id);
    let from_tmdb = *metadata.source() == MetadataSource::Tmdb;
    let tmdb_rating = from_tmdb.then(|| metadata.rating()).flatten();
    let genres = from_tmdb.then(|| metadata.genres()).flatten();
    SuppliedMediaFacts::new(kind, metadata.tmdb_id(), imdb_id, None, metadata.year())
        .with_tmdb_rating(tmdb_rating)
        .with_genre(genres.map(Vec::as_slice))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{MediaMetadata, MovieMetadata, SeriesMetadata};

    #[test]
    fn maps_movie_metadata_to_supplied_facts() {
        let metadata =
            MediaMetadata::Movie(MovieMetadata { tmdb_id: Some(603), year: Some(1999), ..MovieMetadata::default() });

        let supplied = supplied_facts_from_metadata(&metadata);

        assert_eq!(supplied.kind, MediaItemKind::Movie);
        assert_eq!(supplied.tmdb_id, Some(603));
        assert_eq!(supplied.release_year, Some(1999));
    }

    #[test]
    fn maps_metadata_imdb_ids_to_supplied_facts() {
        let movie = MediaMetadata::Movie(MovieMetadata {
            tmdb_id: Some(603),
            imdb_id: Some("tt0133093".to_string()),
            ..MovieMetadata::default()
        });

        assert_eq!(supplied_facts_from_metadata(&movie).imdb_id, Some(133_093));

        let series = MediaMetadata::Series(SeriesMetadata {
            tmdb_id: Some(1396),
            imdb_id: Some("tt0903747".to_string()),
            ..SeriesMetadata::default()
        });

        assert_eq!(supplied_facts_from_metadata(&series).imdb_id, Some(903_747));

        let untagged =
            MediaMetadata::Movie(MovieMetadata { tmdb_id: Some(603), imdb_id: None, ..MovieMetadata::default() });
        assert_eq!(supplied_facts_from_metadata(&untagged).imdb_id, None);

        let malformed = MediaMetadata::Series(SeriesMetadata {
            imdb_id: Some("not-an-id".to_string()),
            ..SeriesMetadata::default()
        });
        assert_eq!(supplied_facts_from_metadata(&malformed).imdb_id, None);
    }

    #[test]
    fn maps_series_metadata_to_supplied_facts() {
        let metadata = MediaMetadata::Series(SeriesMetadata {
            tmdb_id: Some(1396),
            year: Some(2008),
            ..SeriesMetadata::default()
        });

        let supplied = supplied_facts_from_metadata(&metadata);

        assert_eq!(supplied.kind, MediaItemKind::Series);
        assert_eq!(supplied.tmdb_id, Some(1396));
        assert_eq!(supplied.release_year, Some(2008));
    }

    #[test]
    fn maps_tmdb_rating_only_for_tmdb_source_and_valid_range() {
        let valid = MediaMetadata::Movie(MovieMetadata {
            tmdb_id: Some(603),
            rating: Some(8.7),
            source: MetadataSource::Tmdb,
            ..MovieMetadata::default()
        });
        assert_eq!(supplied_facts_from_metadata(&valid).tmdb_rating, Some(8.7));

        for ignored in [Some(0.0), Some(-1.0), Some(10.1), Some(f64::NAN), None] {
            let meta = MediaMetadata::Series(SeriesMetadata {
                tmdb_id: Some(1396),
                rating: ignored,
                source: MetadataSource::Tmdb,
                ..SeriesMetadata::default()
            });
            assert_eq!(supplied_facts_from_metadata(&meta).tmdb_rating, None);
        }

        for non_tmdb in [MetadataSource::KodiNfo, MetadataSource::FilenameParsed, MetadataSource::Manual] {
            let meta = MediaMetadata::Movie(MovieMetadata {
                tmdb_id: Some(603),
                rating: Some(8.7),
                source: non_tmdb,
                ..MovieMetadata::default()
            });
            assert_eq!(supplied_facts_from_metadata(&meta).tmdb_rating, None);
        }
    }

    #[test]
    fn maps_tmdb_genres_joined_only_for_tmdb_source() {
        let movie = MediaMetadata::Movie(MovieMetadata {
            tmdb_id: Some(603),
            genres: Some(vec!["Science Fiction".to_string(), "Action".to_string()]),
            source: MetadataSource::Tmdb,
            ..MovieMetadata::default()
        });
        assert_eq!(supplied_facts_from_metadata(&movie).genre.as_deref(), Some("Science Fiction, Action"));

        let series = MediaMetadata::Series(SeriesMetadata {
            tmdb_id: Some(1396),
            genres: Some(vec!["Drama".to_string(), "Crime".to_string()]),
            source: MetadataSource::Tmdb,
            ..SeriesMetadata::default()
        });
        assert_eq!(supplied_facts_from_metadata(&series).genre.as_deref(), Some("Drama, Crime"));

        for non_tmdb in [MetadataSource::KodiNfo, MetadataSource::FilenameParsed, MetadataSource::Manual] {
            let meta = MediaMetadata::Movie(MovieMetadata {
                tmdb_id: Some(603),
                genres: Some(vec!["Action".to_string()]),
                source: non_tmdb,
                ..MovieMetadata::default()
            });
            assert_eq!(supplied_facts_from_metadata(&meta).genre, None);
        }

        for genres in [None, Some(vec![]), Some(vec![String::new(), " ".to_string()])] {
            let meta = MediaMetadata::Series(SeriesMetadata {
                tmdb_id: Some(1396),
                genres,
                source: MetadataSource::Tmdb,
                ..SeriesMetadata::default()
            });
            assert_eq!(supplied_facts_from_metadata(&meta).genre, None);
        }
    }
}
