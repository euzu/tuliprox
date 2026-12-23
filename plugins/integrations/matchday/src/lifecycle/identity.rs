//! Stable channel identity and stream feed sides.
//!
//! An event channel's identity is its XMLTV channel id: the event (with its
//! card segment), the exception keyword and the separated feed each add a
//! suffix, so every variant gets its own guide entry and template variables
//! resolve per channel. The id never depends on the channel name, which is
//! rendered later and may change with a template edit.

use crate::model::Event;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// The XMLTV channel id prefix of an event channel.
pub const EVENT_TVG_PREFIX: &str = "matchday-event-";

/// Which side of an event a feed belongs to.
///
/// The tri-state lives at the caller: `Option<FeedSide>` where `None` means
/// unknown. Unknown is a real answer — a national broadcast, a sport without
/// sides, or a feed team matching neither side — and is never coerced into
/// `Away` by failing to prove `Home`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeedSide {
    Home,
    Away,
}

impl FeedSide {
    /// The stored name.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            FeedSide::Home => "home",
            FeedSide::Away => "away",
        }
    }

    /// Parses `home`/`away`, ignoring case; anything else is unknown.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "home" => Some(FeedSide::Home),
            "away" => Some(FeedSide::Away),
            _ => None,
        }
    }
}

impl std::fmt::Display for FeedSide {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { formatter.write_str(self.as_str()) }
}

/// The event id a segment channel uses (`401547679-prelims`).
#[must_use]
pub fn effective_event_id(event_id: &str, segment: Option<&str>) -> String {
    match segment.map(str::trim).filter(|segment| !segment.is_empty()) {
        Some(segment) => format!("{event_id}-{segment}"),
        None => event_id.to_string(),
    }
}

/// The event id part of a segment-aware channel id, or the whole id.
/// A numeric suffix belongs to the provider id (`mlbstats-100`), not to a
/// segment; segments are words (`401-sprint`), so only a word suffix is cut.
#[must_use]
pub fn base_event_id(effective_event_id: &str) -> &str {
    match effective_event_id.rsplit_once('-') {
        Some((base, suffix)) if !suffix.is_empty() && !suffix.bytes().all(|byte| byte.is_ascii_digit()) => base,
        _ => effective_event_id,
    }
}

/// Sanitises an exception keyword into a tvg-id-safe slug: lowercase, runs of
/// non-alphanumeric characters become one hyphen, and the ends are trimmed.
///
/// `4K HDR` becomes `4k-hdr`, `(ESP)` becomes `esp`, and a label with no ASCII
/// alphanumerics at all becomes empty.
#[must_use]
pub fn slugify_keyword(keyword: &str) -> String {
    let mut slug = String::with_capacity(keyword.len());
    let mut pending_separator = false;
    for ch in keyword.trim().chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            if pending_separator && !slug.is_empty() {
                slug.push('-');
            }
            pending_separator = false;
            slug.push(ch);
        } else {
            pending_separator = true;
        }
    }
    slug
}

/// A short stable digest of a raw label: the first four bytes of its SHA-256,
/// as eight lowercase hex digits.
///
/// It disambiguates labels a slug cannot carry — a label with no ASCII
/// alphanumerics has no slug at all, and two such labels would otherwise share
/// the id of the un-keyworded channel.
#[must_use]
pub fn label_discriminator(label: &str) -> String {
    let digest = Sha256::digest(label.trim().as_bytes());
    digest.iter().take(4).map(|byte| format!("{byte:02x}")).collect()
}

/// The keyword part of a channel id, or `None` for a blank label.
///
/// The slug when one exists, else a [`label_discriminator`] of the raw label.
#[must_use]
pub fn keyword_id_part(keyword: &str) -> Option<String> {
    if keyword.trim().is_empty() {
        return None;
    }
    let slug = slugify_keyword(keyword);
    Some(if slug.is_empty() { label_discriminator(keyword) } else { slug })
}

/// The XMLTV channel id of an event channel.
///
/// `matchday-event-{event_id}`, then the card segment, the keyword slug and
/// `feed-{team}` as they apply. The segment is kept as given, as it is part of
/// the stored event id and must match it.
#[must_use]
pub fn event_tvg_id(
    event_id: &str,
    segment: Option<&str>,
    keyword: Option<&str>,
    feed_team_id: Option<&str>,
) -> String {
    let mut id = format!("{EVENT_TVG_PREFIX}{event_id}");
    if let Some(segment) = segment.map(str::trim).filter(|segment| !segment.is_empty()) {
        id.push('-');
        id.push_str(segment);
    }
    if let Some(part) = keyword.and_then(keyword_id_part) {
        id.push('-');
        id.push_str(&part);
    }
    if let Some(part) = feed_team_id.and_then(keyword_id_part) {
        id.push_str("-feed-");
        id.push_str(&part);
    }
    id
}

/// The words an event is named with: its name, short name and venue country.
///
/// Exception keywords never fire on a term the event itself is named with —
/// an `Ignore` keyword for "Spanish" must not drop the Spanish Grand Prix.
#[must_use]
pub fn event_identity_text(event: &Event) -> String {
    let mut parts: Vec<&str> = Vec::new();
    if !event.name.is_empty() {
        parts.push(&event.name);
    }
    if !event.short_name.is_empty() {
        parts.push(&event.short_name);
    }
    if let Some(country) = event.venue.as_ref().and_then(|venue| venue.country.as_deref()) {
        if !country.is_empty() {
            parts.push(country);
        }
    }
    parts.join(" | ")
}

/// A stream's feed side, or `None` when it cannot be known.
///
/// Most explicit signal first: a feed marker in the stream name, then the side
/// a team-only match found, then derivation from the feed team against the
/// event's two sides.
#[must_use]
pub fn resolve_feed_side(
    event: Option<&Event>,
    feed_hint: Option<FeedSide>,
    matched_side: Option<FeedSide>,
    feed_team_id: Option<&str>,
) -> Option<FeedSide> {
    if feed_hint.is_some() {
        return feed_hint;
    }
    if matched_side.is_some() {
        return matched_side;
    }
    let event = event?;
    let feed_team_id = feed_team_id?;
    if !event.home.id.is_empty() && event.home.id == feed_team_id {
        return Some(FeedSide::Home);
    }
    if !event.away.id.is_empty() && event.away.id == feed_team_id {
        return Some(FeedSide::Away);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Venue, templates::testing};

    #[test]
    fn keywords_slugify_to_a_tvg_safe_form() {
        assert_eq!(slugify_keyword("Spanish"), "spanish");
        assert_eq!(slugify_keyword("Peyton and Eli"), "peyton-and-eli");
        assert_eq!(slugify_keyword("4K HDR"), "4k-hdr");
        assert_eq!(slugify_keyword("(ESP)"), "esp");
        assert_eq!(slugify_keyword("  French  "), "french");
        assert_eq!(slugify_keyword("En Español"), "en-espa-ol");
        assert_eq!(slugify_keyword("中文"), "");
        assert_eq!(slugify_keyword(""), "");
        assert_eq!(slugify_keyword("ABC.42"), "abc-42");
        assert_eq!(keyword_id_part("4K HDR"), Some("4k-hdr".to_string()));
        assert_eq!(keyword_id_part("   "), None);
        assert_eq!(keyword_id_part("日本語"), Some("77710aed".to_string()));
    }

    #[test]
    fn a_bare_event_id_is_the_whole_identity() {
        assert_eq!(event_tvg_id("401547679", None, None, None), "matchday-event-401547679");
        assert_eq!(event_tvg_id("123", None, Some(""), None), "matchday-event-123");
    }

    #[test]
    fn segment_keyword_and_feed_each_add_a_suffix() {
        assert_eq!(event_tvg_id("401547679", Some("prelims"), None, None), "matchday-event-401547679-prelims");
        assert_eq!(event_tvg_id("401547679", None, Some("Spanish"), None), "matchday-event-401547679-spanish");
        assert_eq!(
            event_tvg_id("401547679", Some("main_card"), Some("French"), None),
            "matchday-event-401547679-main_card-french"
        );
        assert_eq!(
            event_tvg_id("401", Some("prelims"), Some("Spanish"), Some("23")),
            "matchday-event-401-prelims-spanish-feed-23"
        );
    }

    #[test]
    fn a_feed_team_makes_each_feed_its_own_entry() {
        assert_eq!(event_tvg_id("401", None, None, Some("10")), "matchday-event-401-feed-10");
        assert_eq!(event_tvg_id("401", None, None, Some("20")), "matchday-event-401-feed-20");
        assert_eq!(event_tvg_id("123", None, None, Some("ABC.42")), "matchday-event-123-feed-abc-42");
    }

    #[test]
    fn effective_ids_carry_the_segment_and_expose_the_base() {
        assert_eq!(effective_event_id("401", None), "401");
        assert_eq!(effective_event_id("401", Some("")), "401");
        assert_eq!(effective_event_id("401", Some("sprint")), "401-sprint");
        assert_eq!(base_event_id("401-sprint"), "401");
        assert_eq!(base_event_id("401"), "401");
        assert_eq!(base_event_id("abc-def-sprint"), "abc-def");
        assert_eq!(base_event_id("mlbstats-100"), "mlbstats-100", "a numeric suffix is part of the provider id");
        assert_eq!(base_event_id("mlbstats-200"), "mlbstats-200");
        assert_ne!(base_event_id("mlbstats-100"), base_event_id("mlbstats-200"), "two games stay two events");
        assert_eq!(base_event_id("espn-401547679-prelims"), "espn-401547679");
    }

    #[test]
    fn the_event_identity_text_joins_name_short_name_and_country() {
        let mut event = testing::event(
            testing::team("1", "Home", "HOM", "HOM", "f1", "racing"),
            testing::team("2", "Away", "AWY", "AWY", "f1", "racing"),
            "f1",
            "racing",
            0,
        );
        event.name = "Tag Heuer Spanish Grand Prix".to_string();
        event.short_name = "Spanish GP".to_string();
        event.venue =
            Some(Venue { name: "Circuit".to_string(), country: Some("Spain".to_string()), ..Venue::default() });
        assert_eq!(event_identity_text(&event), "Tag Heuer Spanish Grand Prix | Spanish GP | Spain");
        event.venue = None;
        assert_eq!(event_identity_text(&event), "Tag Heuer Spanish Grand Prix | Spanish GP");
    }

    #[test]
    fn a_feed_hint_wins_over_the_matched_side_and_derivation() {
        let event = testing::event(
            testing::team("10", "Home", "HOM", "HOM", "nfl", "football"),
            testing::team("20", "Away", "AWY", "AWY", "nfl", "football"),
            "nfl",
            "football",
            0,
        );
        assert_eq!(
            resolve_feed_side(Some(&event), Some(FeedSide::Away), Some(FeedSide::Home), Some("10")),
            Some(FeedSide::Away)
        );
        assert_eq!(resolve_feed_side(Some(&event), None, Some(FeedSide::Home), Some("20")), Some(FeedSide::Home));
    }

    #[test]
    fn a_feed_team_matching_neither_side_is_unknown() {
        let event = testing::event(
            testing::team("10", "Home", "HOM", "HOM", "nfl", "football"),
            testing::team("20", "Away", "AWY", "AWY", "nfl", "football"),
            "nfl",
            "football",
            0,
        );
        assert_eq!(resolve_feed_side(Some(&event), None, None, Some("30")), None);
        assert_eq!(resolve_feed_side(Some(&event), None, None, None), None);
        assert_eq!(resolve_feed_side(None, None, None, Some("10")), None);
        assert_eq!(resolve_feed_side(Some(&event), None, None, Some("10")), Some(FeedSide::Home));
        assert_eq!(resolve_feed_side(Some(&event), None, None, Some("20")), Some(FeedSide::Away));
    }

    #[test]
    fn feed_sides_parse_their_stored_names() {
        assert_eq!(FeedSide::parse("HOME"), Some(FeedSide::Home));
        assert_eq!(FeedSide::parse(" away "), Some(FeedSide::Away));
        assert_eq!(FeedSide::parse(""), None);
        assert_eq!(FeedSide::Home.as_str(), "home");
        assert_eq!(FeedSide::Away.to_string(), "away");
    }
}
