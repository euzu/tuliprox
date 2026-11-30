//! User data: team aliases and stream corrections.
//!
//! An alias maps a name a stream uses to the provider's team name, so the
//! matcher can resolve surfaces the built-in tables do not know. A correction
//! pins one stream key to an event id, or to [`IGNORE`] to keep it out of the
//! plan entirely. Both are managed through the rpc exports.

use super::chunk;
use crate::matching::team_matcher::UserAlias;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

const ALIASES_KEY: &str = "aliases";
const CORRECTIONS_KEY: &str = "corrections";

/// The correction target that keeps a stream out of every plan.
pub const IGNORE: &str = "__ignore__";

/// One stored alias.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AliasEntry {
    /// The name the stream uses.
    pub alias: String,
    /// The provider's display name for the team.
    pub team_name: String,
    /// The league the team plays in.
    pub league: String,
}

/// The stored aliases.
pub fn aliases() -> Result<Vec<AliasEntry>, String> { Ok(chunk::load(ALIASES_KEY)?.unwrap_or_default()) }

/// The aliases in the shape the matcher reads.
pub fn matcher_aliases() -> Result<Vec<UserAlias>, String> {
    Ok(aliases()?
        .into_iter()
        .map(|entry| UserAlias { alias: entry.alias, team_name: entry.team_name, league: entry.league })
        .collect())
}

/// Adds or replaces the alias `alias` (compared case-insensitively).
pub fn set_alias(alias: &str, team_name: &str, league: &str) -> Result<AliasEntry, String> {
    let alias = alias.trim();
    let team_name = team_name.trim();
    if alias.is_empty() || team_name.is_empty() {
        return Err("`alias` and `team_name` must not be empty".to_string());
    }
    let entry = AliasEntry {
        alias: alias.to_string(),
        team_name: team_name.to_string(),
        league: league.trim().to_ascii_lowercase(),
    };
    let mut stored = aliases()?;
    match stored.iter_mut().find(|existing| existing.alias.eq_ignore_ascii_case(alias)) {
        Some(existing) => *existing = entry.clone(),
        None => stored.push(entry.clone()),
    }
    stored.sort_by_key(|left| left.alias.to_ascii_lowercase());
    chunk::store(ALIASES_KEY, &stored)?;
    Ok(entry)
}

/// Removes the alias `alias`; `true` when one existed.
pub fn delete_alias(alias: &str) -> Result<bool, String> {
    let alias = alias.trim();
    let mut stored = aliases()?;
    let before = stored.len();
    stored.retain(|existing| !existing.alias.eq_ignore_ascii_case(alias));
    if stored.len() == before {
        return Ok(false);
    }
    chunk::store(ALIASES_KEY, &stored)?;
    Ok(true)
}

/// The stored corrections: stream key to event id or [`IGNORE`].
pub fn corrections() -> Result<BTreeMap<String, String>, String> {
    Ok(chunk::load(CORRECTIONS_KEY)?.unwrap_or_default())
}

/// Pins `stream_key` to `event_id`. `None`, `ignore` or [`IGNORE`] pins it to
/// [`IGNORE`].
pub fn set_correction(stream_key: &str, event_id: Option<&str>) -> Result<String, String> {
    let stream_key = stream_key.trim();
    if stream_key.is_empty() {
        return Err("`stream_key` must not be empty".to_string());
    }
    let target = match event_id.map(str::trim).filter(|target| !target.is_empty()) {
        None => IGNORE.to_string(),
        Some(target) if target.eq_ignore_ascii_case("ignore") || target == IGNORE => IGNORE.to_string(),
        Some(target) => target.to_string(),
    };
    let mut stored = corrections()?;
    stored.insert(stream_key.to_string(), target.clone());
    chunk::store(CORRECTIONS_KEY, &stored)?;
    Ok(target)
}

/// Removes the correction of `stream_key`; `true` when one existed.
pub fn delete_correction(stream_key: &str) -> Result<bool, String> {
    let stream_key = stream_key.trim();
    let mut stored = corrections()?;
    if stored.remove(stream_key).is_none() {
        return Ok(false);
    }
    chunk::store(CORRECTIONS_KEY, &stored)?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    #[test]
    fn aliases_round_trip_and_replace_case_insensitively() {
        mock::reset();
        mock::set_now(1_000);
        assert!(aliases().expect("absent aliases read").is_empty());
        set_alias("KC", "Kansas City Chiefs", "NFL").expect("the alias is stored");
        set_alias("kc chiefs", "Kansas City Chiefs", "nfl").expect("the alias is stored");
        let stored = aliases().expect("the aliases read");
        assert_eq!(stored.len(), 2);
        set_alias("KC", "Kansas City Chiefs", "nfl").expect("the alias is replaced");
        let stored = aliases().expect("the aliases read");
        assert_eq!(stored.len(), 2);
        assert_eq!(stored[1].league, "nfl");
        assert!(delete_alias("kc").expect("the alias is deleted"));
        assert!(!delete_alias("kc").expect("deleting nothing is not an error"));
        assert_eq!(matcher_aliases().expect("the matcher view reads").len(), 1);
        assert!(set_alias("", "x", "y").is_err());
    }

    #[test]
    fn corrections_pin_to_an_event_or_to_ignore() {
        mock::reset();
        mock::set_now(1_000);
        assert_eq!(set_correction(" 10 ", Some("evt-1")).expect("the correction is stored"), "evt-1");
        assert_eq!(set_correction("11", None).expect("the correction is stored"), IGNORE);
        assert_eq!(set_correction("12", Some("ignore")).expect("the correction is stored"), IGNORE);
        let stored = corrections().expect("the corrections read");
        assert_eq!(stored.get("10").map(String::as_str), Some("evt-1"));
        assert_eq!(stored.get("11").map(String::as_str), Some(IGNORE));
        assert!(delete_correction("10").expect("the correction is deleted"));
        assert!(!delete_correction("10").expect("deleting nothing is not an error"));
        assert!(set_correction("", Some("x")).is_err());
    }
}
