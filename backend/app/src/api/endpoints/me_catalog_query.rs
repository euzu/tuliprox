//! Search field, comparison and order of the catalog list routes.

use super::me_catalog_api::{catalog_year, listing_rating, CatalogRecordRef};
use crate::api::endpoints::v1_api_playlist::inspect_common::CaseInsensitiveNeedle;
use regex::{Regex, RegexBuilder};
use serde::Deserialize;
use shared::utils::bracketed_year;
use std::{cmp::Ordering, collections::BinaryHeap};

/// Largest compiled size of an expression a user may send.
const PATTERN_SIZE_LIMIT: usize = 1 << 20;

/// Many playlists name the year only in the title.
fn year_of(view: CatalogRecordRef<'_>) -> Option<u32> {
    catalog_year(view.properties()).or_else(|| bracketed_year(view.title()))
}

/// What the search text is compared with.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSearchField {
    /// Name, title or group.
    #[default]
    Any,
    Title,
    RatingGt,
    RatingEq,
    RatingLt,
    YearGt,
    YearEq,
    YearLt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogSort {
    Title,
    Rating,
    Year,
    Added,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CatalogOrder {
    #[default]
    Asc,
    Desc,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumberField {
    Rating,
    Year,
}

/// A number as precise as it was written: `7` equals every rating from 7.0 to 7.9, `7.3` only that one.
#[derive(Debug, Clone, Copy)]
struct NumberSearch {
    field: NumberField,
    wanted: Ordering,
    value: f64,
    whole: bool,
}

impl NumberSearch {
    fn new(field: NumberField, wanted: Ordering, text: &str) -> Option<Self> {
        let value = text.parse::<f64>().ok().filter(|value| value.is_finite())?;
        Some(Self { field, wanted, value, whole: !text.contains('.') })
    }

    fn accepts(&self, value: f64) -> bool {
        // Ratings are shown with one digit; what the user sees is what is compared.
        let shown = format!("{value:.1}").parse().unwrap_or(value);
        let shown = if self.whole && self.wanted == Ordering::Equal { shown.floor() } else { shown };
        let compared = if (shown - self.value).abs() < 1e-6 { Ordering::Equal } else { shown.total_cmp(&self.value) };
        compared == self.wanted
    }
}

enum Search {
    Any(CaseInsensitiveNeedle),
    Title(CaseInsensitiveNeedle),
    Pattern { pattern: Regex, with_group: bool },
    Number(NumberSearch),
}

/// The search of one list request. Titles without the compared value never match.
pub(super) struct CatalogSearch(Search);

impl CatalogSearch {
    /// `Ok(None)` for a blank text. An unreadable number or expression is an error.
    pub(super) fn new(text: Option<&str>, field: CatalogSearchField, regex: bool) -> Result<Option<Self>, ()> {
        let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) else { return Ok(None) };
        let number = |field, wanted| NumberSearch::new(field, wanted, text).map(Search::Number).ok_or(());
        let search = match field {
            CatalogSearchField::RatingGt => number(NumberField::Rating, Ordering::Greater)?,
            CatalogSearchField::RatingEq => number(NumberField::Rating, Ordering::Equal)?,
            CatalogSearchField::RatingLt => number(NumberField::Rating, Ordering::Less)?,
            CatalogSearchField::YearGt => number(NumberField::Year, Ordering::Greater)?,
            CatalogSearchField::YearEq => number(NumberField::Year, Ordering::Equal)?,
            CatalogSearchField::YearLt => number(NumberField::Year, Ordering::Less)?,
            CatalogSearchField::Any | CatalogSearchField::Title if regex => {
                let mut builder = RegexBuilder::new(text);
                let pattern = builder.case_insensitive(true).size_limit(PATTERN_SIZE_LIMIT).build().map_err(|_| ())?;
                Search::Pattern { pattern, with_group: field == CatalogSearchField::Any }
            }
            CatalogSearchField::Any => Search::Any(CaseInsensitiveNeedle::new(Some(text)).ok_or(())?),
            CatalogSearchField::Title => Search::Title(CaseInsensitiveNeedle::new(Some(text)).ok_or(())?),
        };
        Ok(Some(Self(search)))
    }

    pub(super) fn accepts(&self, view: CatalogRecordRef<'_>, replace_rating: bool) -> bool {
        match &self.0 {
            Search::Any(needle) => {
                needle.is_in(view.name()) || needle.is_in(view.title()) || needle.is_in(view.group())
            }
            Search::Title(needle) => needle.is_in(view.name()) || needle.is_in(view.title()),
            Search::Pattern { pattern, with_group } => {
                pattern.is_match(view.name())
                    || pattern.is_match(view.title())
                    || (*with_group && pattern.is_match(view.group()))
            }
            Search::Number(number) => match number.field {
                NumberField::Rating => listing_rating(view.properties(), replace_rating),
                NumberField::Year => year_of(view).map(f64::from),
            }
            .is_some_and(|value| number.accepts(value)),
        }
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
enum SortValue {
    Number(i64),
    Text(String),
}

/// Place of one title in the sorted list; the smaller one stands first. Equal values keep the playlist order.
#[derive(Debug, PartialEq, Eq)]
struct SortEntry {
    value: Option<SortValue>,
    descending: bool,
    position: usize,
    virtual_id: u32,
}

impl Ord for SortEntry {
    fn cmp(&self, other: &Self) -> Ordering {
        // A title without the value stands last in both directions.
        let by_value = match (&self.value, &other.value) {
            (Some(own), Some(other)) if self.descending => other.cmp(own),
            (Some(own), Some(other)) => own.cmp(other),
            (own, other) => other.is_some().cmp(&own.is_some()),
        };
        by_value.then(self.position.cmp(&other.position))
    }
}

impl PartialOrd for SortEntry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> { Some(self.cmp(other)) }
}

/// Finds one page of a sorted list in a single scan. Only the ids up to the end of the page are kept, no records.
pub(super) struct SortedPageBuilder {
    sort: CatalogSort,
    descending: bool,
    replace_rating: bool,
    offset: usize,
    limit: usize,
    position: usize,
    /// The last entry on top; one more than the page needs, to know whether another page follows.
    heap: BinaryHeap<SortEntry>,
}

impl SortedPageBuilder {
    pub(super) fn new(
        sort: CatalogSort,
        order: CatalogOrder,
        replace_rating: bool,
        offset: usize,
        limit: usize,
    ) -> Self {
        let descending = order == CatalogOrder::Desc;
        Self { sort, descending, replace_rating, offset, limit, position: 0, heap: BinaryHeap::new() }
    }

    fn value_of(&self, view: CatalogRecordRef<'_>) -> Option<SortValue> {
        match self.sort {
            CatalogSort::Title => {
                let title = view.title().trim();
                (!title.is_empty()).then(|| SortValue::Text(title.to_lowercase()))
            }
            // Positive floats keep their order as bits.
            CatalogSort::Rating => listing_rating(view.properties(), self.replace_rating)
                .map(|rating| SortValue::Number(rating.to_bits().cast_signed())),
            CatalogSort::Year => year_of(view).map(|year| SortValue::Number(i64::from(year))),
            CatalogSort::Added => view.added_seconds().map(SortValue::Number),
        }
    }

    pub(super) fn take(&mut self, view: CatalogRecordRef<'_>) {
        let entry = SortEntry {
            value: self.value_of(view),
            descending: self.descending,
            position: self.position,
            virtual_id: view.virtual_id(),
        };
        self.position += 1;
        let keep = self.offset.saturating_add(self.limit).saturating_add(1);
        if self.heap.len() < keep {
            self.heap.push(entry);
        } else if let Some(mut last) = self.heap.peek_mut() {
            if entry < *last {
                *last = entry;
            }
        }
    }

    /// The ids of the page in order, and whether another page follows.
    pub(super) fn finish(self) -> (Vec<u32>, bool) {
        let entries = self.heap.into_sorted_vec();
        let has_more = entries.len() > self.offset.saturating_add(self.limit);
        let ids = entries.into_iter().skip(self.offset).take(self.limit).map(|entry| entry.virtual_id).collect();
        (ids, has_more)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn number(field: CatalogSearchField, text: &str) -> NumberSearch {
        match CatalogSearch::new(Some(text), field, false) {
            Ok(Some(CatalogSearch(Search::Number(number)))) => number,
            _ => panic!("{text} is no number search"),
        }
    }

    #[test]
    fn numbers_compare_as_precisely_as_they_are_written() {
        let matching = |field, text: &str| {
            [6.9, 6.96, 7.0, 7.34, 7.9, 8.0]
                .into_iter()
                .filter(|value| number(field, text).accepts(*value))
                .collect::<Vec<_>>()
        };
        // 6.96 is shown as 7.0.
        assert_eq!(matching(CatalogSearchField::RatingEq, "7"), vec![6.96, 7.0, 7.34, 7.9]);
        assert_eq!(matching(CatalogSearchField::RatingEq, "7.3"), vec![7.34]);
        // 6.35 lies just below the middle and is shown as 6.3.
        assert!(number(CatalogSearchField::RatingEq, "6.3").accepts(6.35));
        assert_eq!(matching(CatalogSearchField::RatingGt, "7"), vec![7.34, 7.9, 8.0]);
        assert_eq!(matching(CatalogSearchField::RatingGt, "7.9"), vec![8.0]);
        assert_eq!(matching(CatalogSearchField::RatingLt, "7"), vec![6.9]);
        assert!(number(CatalogSearchField::YearEq, "1999").accepts(1999.0));
        assert!(!number(CatalogSearchField::YearLt, "1999").accepts(1999.0));
    }

    #[test]
    fn unreadable_searches_are_refused_and_blank_ones_match_everything() {
        for (text, field, regex) in [
            ("seven", CatalogSearchField::RatingGt, false),
            ("inf", CatalogSearchField::YearLt, false),
            ("(", CatalogSearchField::Title, true),
            ("(a{1000}){1000}", CatalogSearchField::Any, true),
        ] {
            assert!(CatalogSearch::new(Some(text), field, regex).is_err(), "{text}");
        }
        assert!(matches!(CatalogSearch::new(Some("  "), CatalogSearchField::RatingGt, false), Ok(None)));
        assert!(matches!(CatalogSearch::new(None, CatalogSearchField::Any, true), Ok(None)));
        assert!(matches!(CatalogSearch::new(Some("("), CatalogSearchField::Any, false), Ok(Some(_))));
    }
}
