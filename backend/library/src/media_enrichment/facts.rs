use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaItemKind {
    Movie,
    Series,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaItemFacts {
    pub kind: MediaItemKind,
    pub tmdb_id: Option<u32>,
    pub imdb_id: Option<u32>,
    pub release_date: Option<Arc<str>>,
}

impl MediaItemFacts {
    pub fn new(
        kind: MediaItemKind,
        tmdb_id: Option<u32>,
        imdb_id: Option<u32>,
        release_date: Option<Arc<str>>,
    ) -> Self {
        Self { kind, tmdb_id: valid_tmdb_id(tmdb_id), imdb_id: valid_imdb_id(imdb_id), release_date }
    }

    pub fn movie(tmdb_id: Option<u32>, imdb_id: Option<u32>, release_date: Option<Arc<str>>) -> Self {
        Self::new(MediaItemKind::Movie, tmdb_id, imdb_id, release_date)
    }

    pub fn series(tmdb_id: Option<u32>, imdb_id: Option<u32>, release_date: Option<Arc<str>>) -> Self {
        Self::new(MediaItemKind::Series, tmdb_id, imdb_id, release_date)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct SuppliedMediaFacts {
    pub kind: MediaItemKind,
    pub tmdb_id: Option<u32>,
    pub imdb_id: Option<u32>,
    pub release_date: Option<String>,
    pub release_year: Option<u32>,
    pub tmdb_rating: Option<f32>,
}

impl SuppliedMediaFacts {
    pub fn new(
        kind: MediaItemKind,
        tmdb_id: Option<u32>,
        imdb_id: Option<u32>,
        release_date: Option<String>,
        release_year: Option<u32>,
    ) -> Self {
        Self {
            kind,
            tmdb_id: valid_tmdb_id(tmdb_id),
            imdb_id: valid_imdb_id(imdb_id),
            release_date,
            release_year: valid_year(release_year),
            tmdb_rating: None,
        }
    }

    pub fn with_tmdb_rating(mut self, rating: Option<f64>) -> Self {
        self.tmdb_rating = valid_tmdb_rating(rating);
        self
    }

    pub fn from_release_year(kind: MediaItemKind, year: u32) -> Self { Self::new(kind, None, None, None, Some(year)) }

    fn resolved_release_date(&self) -> Option<String> {
        self.release_date.clone().or_else(|| self.release_year.map(synthetic_release_date_from_year))
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct MediaFactPatch {
    pub tmdb_id: Option<u32>,
    pub imdb_id: Option<u32>,
    pub release_date: Option<String>,
    pub tmdb_rating: Option<f32>,
}

impl MediaFactPatch {
    pub fn is_empty(&self) -> bool {
        self.tmdb_id.is_none() && self.imdb_id.is_none() && self.release_date.is_none() && self.tmdb_rating.is_none()
    }
}

pub fn build_missing_fact_patch(current: &MediaItemFacts, supplied: &SuppliedMediaFacts) -> MediaFactPatch {
    if current.kind != supplied.kind {
        return MediaFactPatch::default();
    }

    MediaFactPatch {
        tmdb_id: current.tmdb_id.is_none().then_some(supplied.tmdb_id).flatten(),
        imdb_id: current.imdb_id.is_none().then_some(supplied.imdb_id).flatten(),
        release_date: current.release_date.is_none().then(|| supplied.resolved_release_date()).flatten(),
        // A rating belongs to the TMDB id that supplied it; it is kept only when the item has no TMDB id yet or the
        // same one.
        tmdb_rating: supplied.tmdb_rating.filter(|_| current.tmdb_id.is_none() || current.tmdb_id == supplied.tmdb_id),
    }
}

pub fn synthetic_release_date_from_year(year: u32) -> String { format!("{year:04}-01-01") }

fn valid_tmdb_id(tmdb_id: Option<u32>) -> Option<u32> { tmdb_id.filter(|id| *id > 0) }

fn valid_imdb_id(imdb_id: Option<u32>) -> Option<u32> { imdb_id.filter(|id| *id > 0) }

fn valid_year(year: Option<u32>) -> Option<u32> { year.filter(|year| (1..=9999).contains(year)) }

#[allow(clippy::cast_possible_truncation)]
fn valid_tmdb_rating(rating: Option<f64>) -> Option<f32> {
    rating.filter(|&value| shared::utils::is_valid_provider_rating(value)).map(|value| value as f32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_fact_patch_keeps_tmdb_rating_only_for_the_same_tmdb_id() {
        let supplied =
            SuppliedMediaFacts::new(MediaItemKind::Movie, Some(603), None, None, None).with_tmdb_rating(Some(8.2));

        let same = build_missing_fact_patch(&MediaItemFacts::movie(Some(603), None, None), &supplied);
        assert_eq!(same.tmdb_rating, Some(8.2));

        let missing = build_missing_fact_patch(&MediaItemFacts::movie(None, None, None), &supplied);
        assert_eq!(missing.tmdb_id, Some(603));
        assert_eq!(missing.tmdb_rating, Some(8.2));

        let zero = build_missing_fact_patch(&MediaItemFacts::movie(Some(0), None, None), &supplied);
        assert_eq!(zero.tmdb_id, Some(603));
        assert_eq!(zero.tmdb_rating, Some(8.2));

        let other = build_missing_fact_patch(&MediaItemFacts::movie(Some(604), None, None), &supplied);
        assert_eq!(other.tmdb_id, None);
        assert_eq!(other.tmdb_rating, None);
    }

    #[test]
    fn missing_fact_patch_fills_tmdb_and_synthetic_release_date() {
        let current = MediaItemFacts::movie(None, None, None);
        let supplied = SuppliedMediaFacts::new(MediaItemKind::Movie, Some(603), None, None, Some(1999));

        let patch = build_missing_fact_patch(&current, &supplied);

        assert_eq!(patch.tmdb_id, Some(603));
        assert_eq!(patch.release_date.as_deref(), Some("1999-01-01"));
    }

    #[test]
    fn missing_fact_patch_does_not_overwrite_current_facts() {
        let current = MediaItemFacts::series(Some(1396), None, Some(Arc::<str>::from("2008-01-20")));
        let supplied = SuppliedMediaFacts::new(MediaItemKind::Series, Some(999), None, None, Some(2009));

        let patch = build_missing_fact_patch(&current, &supplied);

        assert!(patch.is_empty());
    }

    #[test]
    fn missing_fact_patch_ignores_wrong_media_kind() {
        let current = MediaItemFacts::movie(None, None, None);
        let supplied = SuppliedMediaFacts::new(MediaItemKind::Series, Some(1396), None, None, Some(2008));

        let patch = build_missing_fact_patch(&current, &supplied);

        assert!(patch.is_empty());
    }

    #[test]
    fn supplied_explicit_release_date_wins_over_year() {
        let current = MediaItemFacts::series(None, None, None);
        let supplied =
            SuppliedMediaFacts::new(MediaItemKind::Series, None, None, Some("2008-01-20".to_string()), Some(2009));

        let patch = build_missing_fact_patch(&current, &supplied);

        assert_eq!(patch.release_date.as_deref(), Some("2008-01-20"));
    }

    #[test]
    fn zero_ids_and_years_are_not_trusted_facts() {
        let current = MediaItemFacts::movie(None, None, None);
        let supplied = SuppliedMediaFacts::new(MediaItemKind::Movie, Some(0), None, None, Some(0));

        let patch = build_missing_fact_patch(&current, &supplied);

        assert!(patch.is_empty());
    }

    #[test]
    fn missing_fact_patch_fills_the_imdb_id() {
        let current = MediaItemFacts::movie(None, None, None);
        let supplied = SuppliedMediaFacts::new(MediaItemKind::Movie, None, Some(6_549_510), None, None);

        let patch = build_missing_fact_patch(&current, &supplied);

        assert_eq!(patch.imdb_id, Some(6_549_510));
        assert!(!patch.is_empty());
    }

    #[test]
    fn existing_imdb_id_is_not_overwritten() {
        let current = MediaItemFacts::series(Some(1396), Some(1_111_111), None);
        let supplied = SuppliedMediaFacts::new(MediaItemKind::Series, None, Some(2_222_222), None, None);

        let patch = build_missing_fact_patch(&current, &supplied);

        assert_eq!(patch.imdb_id, None);
        assert!(patch.is_empty());
    }

    #[test]
    fn synthetic_release_date_is_zero_padded() {
        assert_eq!(synthetic_release_date_from_year(99), "0099-01-01");
    }

    #[test]
    fn years_over_9999_are_not_trusted_facts() {
        let current = MediaItemFacts::movie(None, None, None);
        let supplied = SuppliedMediaFacts::new(MediaItemKind::Movie, None, None, None, Some(10000));

        let patch = build_missing_fact_patch(&current, &supplied);

        assert!(patch.is_empty());
    }
}
