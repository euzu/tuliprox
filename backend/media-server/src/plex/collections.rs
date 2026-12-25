//! Collection based playlist groups for Plex libraries.
//!
//! The library listing (`/library/sections/{id}/all`) only carries the first few tags of an
//! item, so the collections an item belongs to cannot be read from there. The members are
//! asked from each matching collection instead, which also covers smart collections.

use crate::{
    non_blank_arc,
    plex::dto::{PlexDirectoryDto, PlexMediaContainerDto},
};
use shared::model::{MediaServerCollectionGroupDto, MediaServerLibraryKind};
use std::sync::Arc;

/// A collection whose members go into the playlist group `group`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PlexCollectionGroupTarget {
    pub rating_key: Arc<str>,
    pub group: Arc<str>,
}

/// The collections of one library that match a rule, each with the group of its first
/// matching rule.
///
/// The result is ordered by rule and then by listing order. A caller that lets the first
/// target of an item win therefore gives earlier rules precedence over later ones.
pub(crate) fn collection_group_targets<'a>(
    rules: &[MediaServerCollectionGroupDto],
    collections: impl IntoIterator<Item = &'a PlexDirectoryDto>,
) -> Vec<PlexCollectionGroupTarget> {
    let mut targets: Vec<(usize, PlexCollectionGroupTarget)> = collections
        .into_iter()
        .filter(|collection| is_type(collection.item_type.as_deref(), "collection"))
        .filter_map(|collection| {
            let rating_key = non_blank_arc(collection.rating_key.as_deref())?;
            let title = collection.title.as_deref().map(str::trim).filter(|title| !title.is_empty())?;
            let (rule_index, group) =
                rules.iter().enumerate().find_map(|(index, rule)| Some((index, rule.resolve_group(title)?)))?;
            Some((rule_index, PlexCollectionGroupTarget { rating_key, group: Arc::from(group) }))
        })
        .collect();
    // Stable: collections of one rule keep their listing order.
    targets.sort_by_key(|(rule_index, _)| *rule_index);
    targets.into_iter().map(|(_, target)| target).collect()
}

/// The rating keys of the collection members on one page that carry a playlist group:
/// movies in a movie library and shows in a TV library. Episodes follow their show, so
/// collections of seasons or episodes assign nothing.
pub(crate) fn collection_member_ids(kind: MediaServerLibraryKind, container: &PlexMediaContainerDto) -> Vec<Arc<str>> {
    match kind {
        MediaServerLibraryKind::Movies => container
            .videos
            .iter()
            .filter(|video| is_type(video.item_type.as_deref(), "movie"))
            .filter_map(|video| non_blank_arc(video.rating_key.as_deref()))
            .collect(),
        MediaServerLibraryKind::TvShows => container
            .directories
            .iter()
            .filter(|directory| is_type(directory.item_type.as_deref(), "show"))
            .filter_map(|directory| non_blank_arc(directory.rating_key.as_deref()))
            .collect(),
        MediaServerLibraryKind::Unsupported => Vec::new(),
    }
}

/// A missing type attribute is accepted, like in the catalog listing.
fn is_type(item_type: Option<&str>, expected: &str) -> bool {
    item_type.is_none_or(|item_type| item_type.eq_ignore_ascii_case(expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(pattern: &str, group: Option<&str>) -> MediaServerCollectionGroupDto {
        MediaServerCollectionGroupDto { pattern: pattern.to_string(), group: group.map(str::to_string) }
    }

    fn container(xml: &str) -> PlexMediaContainerDto { quick_xml::de::from_str(xml).expect("Plex XML decodes") }

    fn target(rating_key: &str, group: &str) -> PlexCollectionGroupTarget {
        PlexCollectionGroupTarget { rating_key: rating_key.into(), group: group.into() }
    }

    #[test]
    fn targets_take_the_group_of_the_first_matching_rule_and_follow_rule_order() {
        let listing = container(
            r#"<MediaContainer size="5">
                <Directory ratingKey="10" type="collection" title="Crave Movies"/>
                <Directory ratingKey="11" type="collection" title="Netflix Movies"/>
                <Directory ratingKey="12" type="collection" title="Action Movies"/>
                <Directory ratingKey="13" type="collection" title="Netflix Originals"/>
                <Directory ratingKey="14" type="collection" title="  "/>
            </MediaContainer>"#,
        );
        let rules = [rule("^Netflix", Some("Netflix")), rule(r"^(Crave|Netflix) Movies$", Some("$1"))];

        let targets = collection_group_targets(&rules, &listing.directories);

        assert_eq!(targets, vec![target("11", "Netflix"), target("13", "Netflix"), target("10", "Crave")]);
    }

    #[test]
    fn targets_use_the_collection_title_without_a_group_template() {
        let listing = container(
            r#"<MediaContainer size="2">
                <Directory ratingKey="10" type="collection" title="Apple TV Shows"/>
                <Directory ratingKey="11" type="playlist" title="Apple TV Mix"/>
            </MediaContainer>"#,
        );

        let targets = collection_group_targets(&[rule("^Apple TV", None)], &listing.directories);

        assert_eq!(targets, vec![target("10", "Apple TV Shows")]);
    }

    #[test]
    fn targets_skip_collections_whose_group_resolves_to_blank() {
        let listing = container(
            r#"<MediaContainer size="1"><Directory ratingKey="10" type="collection" title="Netflix"/></MediaContainer>"#,
        );

        let none = Vec::<PlexCollectionGroupTarget>::new();
        assert_eq!(collection_group_targets(&[rule("^Netflix( .+)?$", Some("$1"))], &listing.directories), none);
        assert_eq!(collection_group_targets(&[], &listing.directories), none);
    }

    #[test]
    fn members_are_movies_in_movie_libraries_and_shows_in_tv_libraries() {
        let children = container(
            r#"<MediaContainer size="5">
                <Video ratingKey="1" type="movie" title="Movie"/>
                <Video ratingKey="2" type="episode" title="Episode"/>
                <Video ratingKey=" " type="movie" title="Blank"/>
                <Directory ratingKey="3" type="show" title="Show"/>
                <Directory ratingKey="4" type="season" title="Season"/>
            </MediaContainer>"#,
        );

        assert_eq!(collection_member_ids(MediaServerLibraryKind::Movies, &children), vec![Arc::<str>::from("1")]);
        assert_eq!(collection_member_ids(MediaServerLibraryKind::TvShows, &children), vec![Arc::<str>::from("3")]);
        assert_eq!(collection_member_ids(MediaServerLibraryKind::Unsupported, &children), Vec::<Arc<str>>::new());
    }
}
