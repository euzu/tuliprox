//! A Live spelling is evidence for an exact guide key, or for one unambiguous ASCII alias.
use crate::utils::with_folded_epg_id;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

enum Spelling<K> {
    Missing,
    Unique(K),
    Ambiguous,
}

impl<K: Eq> Spelling<K> {
    fn observe(&mut self, key: K) {
        match self {
            Self::Missing => *self = Self::Unique(key),
            Self::Unique(previous) if previous != &key => *self = Self::Ambiguous,
            _ => {}
        }
    }

    fn unique(self) -> Option<K> {
        if let Self::Unique(key) = self {
            Some(key)
        } else {
            None
        }
    }
}

/// Indexed config lookups already know the exact hit. Only scan the configured keys on a miss.
/// A key repeated in both the replay and the editorial selection is still one spelling.
pub(super) fn playlist_guide_key<'a>(
    exact: Option<&'a str>,
    keys: impl Iterator<Item = &'a str>,
    allow_aliases: bool,
    live: &str,
) -> Option<&'a str> {
    if exact.is_some() || !allow_aliases {
        return exact;
    }
    let mut alias = Spelling::Missing;
    for key in keys.filter(|key| key.eq_ignore_ascii_case(live)) {
        alias.observe(key);
        if matches!(alias, Spelling::Ambiguous) {
            break;
        }
    }
    alias.unique()
}

/// What the viewer's filtered Live listing can tell us before opening the guide.
/// Exact keys can be queried directly; a playlist spelling is not itself a storage key.
pub enum GuideKeySelection {
    Exact(Vec<Arc<str>>),
    PlaylistAliases(Vec<Arc<str>>),
}

impl GuideKeySelection {
    /// Storage keys to query in this publication. Only aliases need a scan of its key index.
    pub fn storage_keys<E, I>(self, published: impl FnOnce() -> I) -> Result<Vec<Arc<str>>, E>
    where
        I: Iterator<Item = Result<Arc<str>, E>>,
    {
        let live = match self {
            Self::Exact(keys) => return Ok(keys),
            Self::PlaylistAliases(live) => live,
        };
        if live.is_empty() {
            return Ok(Vec::new());
        }
        let mut missing: HashSet<&str> = live.iter().map(AsRef::as_ref).collect();
        let mut aliases: HashMap<_, _> =
            missing.iter().map(|id| (id.to_ascii_lowercase(), Spelling::Missing)).collect();
        let mut resolved = Vec::new();
        for key in published() {
            let key = key?;
            let exact = missing.remove(key.as_ref());
            with_folded_epg_id(&key, |folded| {
                if exact {
                    // The exact key is already in the result. No fallback in this class could add
                    // another key: a different spelling would make the alias ambiguous.
                    aliases.remove(folded);
                } else if let Some(alias) = aliases.get_mut(folded) {
                    alias.observe(key.clone());
                }
            });
            if exact {
                resolved.push(key);
                if missing.is_empty() {
                    break;
                }
            }
        }
        resolved.extend(aliases.into_values().filter_map(Spelling::unique));
        Ok(resolved)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_and_published_keys_agree_on_exact_unique_ambiguous_and_missing_spellings() {
        let keys = ["Cine", "TCM", "Tcm", "TcM", "Cine", "Été"];
        for (live, expected) in [
            ("TCM", Some("TCM")),
            ("Tcm", Some("Tcm")),
            ("tcm", None),
            ("CINE", Some("Cine")),
            ("ÉTé", Some("Été")),
            ("été", None),
            ("other", None),
        ] {
            let exact = keys.iter().copied().find(|&key| key == live);
            assert_eq!(playlist_guide_key(exact, keys.into_iter(), false, live), exact);
            assert_eq!(playlist_guide_key(exact, keys.into_iter(), true, live), expected);
            let resolved = GuideKeySelection::PlaylistAliases(vec![live.into()])
                .storage_keys(|| keys.map(|s| Ok::<_, ()>(s.into())).into_iter())
                .unwrap();
            assert_eq!(resolved.iter().map(AsRef::as_ref).collect::<Vec<&str>>(), expected.as_slice());
        }
        let live = ["TCM", "tcm", "Tcm", "TCM", "cine", "Cine"].map(Arc::from);
        let mut resolved = GuideKeySelection::PlaylistAliases(live.into())
            .storage_keys(|| keys.map(|s| Ok::<_, ()>(s.into())).into_iter())
            .unwrap();
        resolved.sort_unstable();
        assert_eq!(resolved, ["Cine", "TCM", "Tcm"].map(Arc::from));
        let exact = GuideKeySelection::Exact(vec!["CINE".into()]);
        assert_eq!(exact.storage_keys(|| std::iter::once(Err("unexpected index scan"))).unwrap(), [Arc::from("CINE")]);
    }
}
