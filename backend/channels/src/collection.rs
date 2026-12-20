//! Collection candidates and the resolver trait.
//!
//! A resolver turns a channel source (a library filter, a playlist, or a
//! catalog query) into the flat candidate list the enumerators walk. The
//! channels core stays free of library types: hosts translate their entries
//! into [`PlayoutCandidate`] values and own the query itself.

use serde::{Deserialize, Serialize};

/// Sort key of one candidate inside its collection.
///
/// Missing numbers sort before present ones, so music (no season or episode)
/// still orders by [`OrderKey::track`] and then by title.
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OrderKey {
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub track: Option<u32>,
    pub title: String,
}

impl OrderKey {
    pub fn new(title: impl Into<String>) -> Self {
        Self { season: None, episode: None, track: None, title: title.into() }
    }

    pub fn season_episode(season: u32, episode: u32, title: impl Into<String>) -> Self {
        Self { season: Some(season), episode: Some(episode), track: None, title: title.into() }
    }

    pub fn track(number: u32, title: impl Into<String>) -> Self {
        Self { season: None, episode: None, track: Some(number), title: title.into() }
    }
}

/// One playable entry of a collection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlayoutCandidate {
    pub id: String,
    pub duration_ms: u64,
    /// Album, show, or playlist name. Season-episode ordering groups by it.
    pub group: Option<String>,
    pub order_key: OrderKey,
}

impl PlayoutCandidate {
    pub fn new(id: impl Into<String>, duration_ms: u64, title: impl Into<String>) -> Self {
        Self { id: id.into(), duration_ms, group: None, order_key: OrderKey::new(title) }
    }

    pub fn with_group(mut self, group: impl Into<String>) -> Self {
        self.group = Some(group.into());
        self
    }

    pub fn with_order_key(mut self, order_key: OrderKey) -> Self {
        self.order_key = order_key;
        self
    }

    pub fn season_episode(
        id: impl Into<String>,
        duration_ms: u64,
        group: impl Into<String>,
        season: u32,
        episode: u32,
        title: impl Into<String>,
    ) -> Self {
        Self {
            id: id.into(),
            duration_ms,
            group: Some(group.into()),
            order_key: OrderKey::season_episode(season, episode, title),
        }
    }
}

/// Resolves a channel source into its current candidates.
///
/// An empty result is valid: playouts built over it stay empty and hosts
/// answer with an unavailable stream instead of starting an encoder.
pub trait CollectionResolver: Send + Sync {
    fn resolve(&self) -> Vec<PlayoutCandidate>;
}

/// Resolver over a fixed candidate list. Hosts use it for tests and for
/// sources that already hold a snapshot.
#[derive(Debug, Clone, Default)]
pub struct StaticResolver {
    candidates: Vec<PlayoutCandidate>,
}

impl StaticResolver {
    pub fn new(candidates: Vec<PlayoutCandidate>) -> Self { Self { candidates } }
}

impl CollectionResolver for StaticResolver {
    fn resolve(&self) -> Vec<PlayoutCandidate> { self.candidates.clone() }
}

/// Looks one candidate up by id. Playout extension uses it to spot entries
/// that disappeared from the collection after the plan was built.
pub fn find_candidate<'a>(collection: &'a [PlayoutCandidate], id: &str) -> Option<&'a PlayoutCandidate> {
    collection.iter().find(|entry| entry.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn order_key_sorts_missing_numbers_first() {
        let plain = OrderKey::new("b");
        let tracked = OrderKey::track(1, "a");
        let episode = OrderKey::season_episode(1, 1, "z");
        assert!(plain < tracked);
        assert!(tracked < episode);
    }

    #[test]
    fn static_resolver_returns_its_candidates() {
        let source = StaticResolver::new(vec![PlayoutCandidate::new("a", 100, "A")]);
        let candidates = source.resolve();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0].id, "a");
        assert_eq!(find_candidate(&candidates, "a").map(|entry| entry.duration_ms), Some(100));
        assert_eq!(find_candidate(&candidates, "missing"), None);
    }

    #[test]
    fn empty_resolver_resolves_to_nothing() {
        let resolver = StaticResolver::default();
        assert_eq!(resolver.resolve().len(), 0);
    }
}
