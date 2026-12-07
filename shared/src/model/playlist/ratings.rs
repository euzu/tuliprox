use crate::{
    model::{info_doc_utils::InfoDocUtils, VideoStreamProperties},
    utils::is_valid_provider_rating,
};

pub(super) fn replaced_rating(replace_rating: bool, effective_rating: Option<f32>) -> Option<f64> {
    if !replace_rating {
        return None;
    }
    effective_rating.filter(|rating| rating.is_finite() && *rating > 0.0).map(f64::from)
}

/// The two fields published by `get_vod_streams`, before missing values become an empty string and zero.
pub(crate) struct MovieListingRatings<'a> {
    video: &'a VideoStreamProperties,
    replacement: Option<f64>,
}

impl MovieListingRatings<'_> {
    pub(crate) fn out_of_ten(&self) -> Option<f64> { self.replacement.or(self.video.rating) }

    pub(crate) fn out_of_five(&self) -> Option<f64> {
        self.replacement.map(|rating| rating / 2.0).or(self.video.rating_5based)
    }
}

impl VideoStreamProperties {
    pub(crate) fn listing_ratings(&self, replace_rating: bool) -> MovieListingRatings<'_> {
        MovieListingRatings { video: self, replacement: replaced_rating(replace_rating, self.effective_rating) }
    }

    /// One score and its scale, using the listing's precision. Its zero placeholders are not reviews.
    pub fn listing_star_rating(&self, replace_rating: bool) -> Option<(String, u8)> {
        let listing = self.listing_ratings(replace_rating);
        if let Some(ten) = listing.out_of_ten().filter(|&n| is_valid_provider_rating(n)) {
            let text = InfoDocUtils::limited(ten);
            if text != "0" {
                return Some((text, 10));
            }
        }
        // A replacement's five-point field is just half the same score, not a stored fallback.
        if listing.replacement.is_some() {
            return None;
        }
        self.rating_5based.filter(|&n| n > 0.0 && n <= 5.0).map(|five| (five.to_string(), 5))
    }
}

#[cfg(test)]
mod tests {
    use crate::model::VideoStreamProperties;

    #[test]
    fn star_rating_skips_placeholders_and_preserves_a_stored_five_point_score() {
        for (ten, five, expected) in [
            (Some(10.0), Some(1.0), Some(("10", 10))),
            (None, Some(5.0), Some(("5", 5))),
            (Some(0.001), Some(3.125), Some(("3.125", 5))), // The listing prints this ten-point value as zero.
            (Some(f64::NAN), Some(2.5), Some(("2.5", 5))),
            (Some(f64::INFINITY), Some(f64::NEG_INFINITY), None),
            (Some(-1.0), Some(0.0), None),
        ] {
            let video = VideoStreamProperties { rating: ten, rating_5based: five, ..Default::default() };
            assert_eq!(video.listing_star_rating(true), expected.map(|(n, scale)| (n.to_owned(), scale)));
        }
    }

    #[test]
    fn an_unusable_replacement_does_not_expose_a_score_missing_from_the_listing() {
        for effective in [0.001, 12.0] {
            let video = VideoStreamProperties {
                effective_rating: Some(effective),
                rating: Some(7.5),
                rating_5based: Some(3.75),
                ..Default::default()
            };
            assert_eq!(video.listing_star_rating(true), None);
            assert_eq!(video.listing_star_rating(false), Some(("7.5".to_owned(), 10)));
        }
    }
}
