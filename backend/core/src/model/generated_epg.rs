//! Guides built from channel names.
//!
//! Only the plan of a channel is kept, a few hundred bytes. Its programmes are created when the guide of the
//! target is written, one channel at a time.

use crate::{
    model::IcsDummyConfig,
    utils::{fold_epg_id_arc, with_folded_epg_id},
};
use chrono_tz::Tz;
use shared::utils::Internable;
use std::{collections::HashMap, sync::Arc};

pub const GENERATED_GUIDE_ID_PREFIX: &str = "tp-gen.";

/// The guide id of a channel without a real guide. It comes from the identity of the channel and never from its
/// name, which providers change daily. Of the url only the stream file counts, so a new host or new credentials
/// keep the id.
pub fn generated_guide_id(uuid: &[u8], url: &str) -> Arc<str> {
    let address = url.split(['?', '#', '|']).next().unwrap_or_default();
    let path = match address.split_once("://") {
        Some((_, rest)) => rest.split_once('/').map_or("", |(_, path)| path),
        None => address,
    };
    let file = path.rsplit('/').next().unwrap_or_default();
    let mut hasher = blake3::Hasher::new();
    hasher.update(uuid);
    hasher.update(file.as_bytes());
    let hash = hasher.finalize().to_hex();
    format!("{GENERATED_GUIDE_ID_PREFIX}{}", &hash.as_str()[..16]).intern()
}

/// The days a generated guide covers, seen from the time of the target run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GuideWindow {
    pub timezone: Tz,
    pub days_past: u16,
    pub days_future: u16,
    /// Time of the target run in seconds since the epoch.
    pub now: i64,
}

#[derive(Debug, Clone)]
pub enum GuidePlan {
    /// The same title in blocks over the whole window.
    Blocks { title: Arc<str>, desc: Option<Arc<str>>, block_hours: u8 },
    /// One event, with optional filler before and after it.
    Event {
        start: i64,
        stop: i64,
        title: Arc<str>,
        desc: Option<Arc<str>>,
        upcoming: Option<Arc<str>>,
        ended: Option<Arc<str>>,
        block_hours: u8,
    },
    /// Filler in the holes of a real guide.
    Gaps(Arc<IcsDummyConfig>),
}

#[derive(Debug, Clone)]
pub struct GeneratedChannel {
    pub id: Arc<str>,
    pub title: Option<Arc<str>>,
    pub icon: Option<Arc<str>>,
    pub plan: GuidePlan,
    pub window: Arc<GuideWindow>,
}

/// The plans of a target, by guide id without regard to case.
#[derive(Debug, Clone, Default)]
pub struct GeneratedGuide {
    channels: HashMap<Arc<str>, GeneratedChannel>,
}

impl GeneratedGuide {
    /// The first plan of an id wins. Returns whether the channel was added.
    pub fn insert(&mut self, channel: GeneratedChannel) -> bool {
        match self.channels.entry(fold_epg_id_arc(&channel.id)) {
            std::collections::hash_map::Entry::Occupied(_) => false,
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(channel);
                true
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&GeneratedChannel> {
        with_folded_epg_id(id, |folded| self.channels.get(folded))
    }

    pub fn retain(&mut self, mut predicate: impl FnMut(&GeneratedChannel) -> bool) {
        self.channels.retain(|_, channel| predicate(channel));
    }

    pub fn channels(&self) -> impl Iterator<Item = &GeneratedChannel> { self.channels.values() }

    pub fn len(&self) -> usize { self.channels.len() }

    pub fn is_empty(&self) -> bool { self.channels.is_empty() }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UUID: [u8; 32] = [7; 32];

    #[test]
    fn the_id_keeps_when_host_and_credentials_change() {
        let id = generated_guide_id(&UUID, "http://old.invalid/live/user/secret/123.ts");

        assert_eq!(id.len(), GENERATED_GUIDE_ID_PREFIX.len() + 16);
        assert!(id.starts_with(GENERATED_GUIDE_ID_PREFIX));
        for url in [
            "https://new.invalid:8080/live/other/changed/123.ts",
            "provider://main/live/user/secret/123.ts?token=abc",
            "http://old.invalid/123.ts|User-Agent=Mozilla/5.0",
        ] {
            assert_eq!(generated_guide_id(&UUID, url), id, "{url}");
        }
    }

    #[test]
    fn the_id_differs_by_channel_and_stream_file() {
        let id = generated_guide_id(&UUID, "http://a.invalid/live/u/p/123.ts");

        assert_ne!(generated_guide_id(&UUID, "http://a.invalid/live/u/p/124.ts"), id);
        assert_ne!(generated_guide_id(&[8; 32], "http://a.invalid/live/u/p/123.ts"), id);
        assert_eq!(
            generated_guide_id(&UUID, "http://a.invalid"),
            generated_guide_id(&UUID, "http://b.invalid"),
            "a host is not a stream file"
        );
    }

    fn channel(id: &str, title: &str) -> GeneratedChannel {
        GeneratedChannel {
            id: id.intern(),
            title: Some(title.intern()),
            icon: None,
            plan: GuidePlan::Blocks { title: title.intern(), desc: None, block_hours: 1 },
            window: Arc::new(GuideWindow { timezone: Tz::UTC, days_past: 0, days_future: 0, now: 0 }),
        }
    }

    #[test]
    fn the_first_plan_of_an_id_wins_without_regard_to_case() {
        let mut guide = GeneratedGuide::default();

        assert!(guide.insert(channel("Sport.One", "first")));
        assert!(!guide.insert(channel("sport.one", "second")));

        assert_eq!(guide.len(), 1);
        assert_eq!(guide.get("SPORT.ONE").and_then(|channel| channel.title.as_deref()), Some("first"));
        guide.retain(|channel| channel.id.as_ref() != "Sport.One");
        assert!(guide.is_empty());
    }
}
