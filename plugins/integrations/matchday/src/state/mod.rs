//! Typed helpers over the plugin KV store.
//!
//! | key | content |
//! | --- | --- |
//! | `inv:<input>` | the live streams of the configured groups |
//! | `match:<input>` | the last match result of the streams a `playlist.loaded` pass examined; rows of earlier passes survive until a complete pass prunes them |
//! | `match:cursor:<input>:<batch>` | where the next `playlist.loaded` call resumes matching in that batch |
//! | `match:pass:<input>` | the batch progress of one `playlist.loaded` pass |
//! | `plan:<binding>` | the previous plan of one destination, for sticky numbers and keep-alive |
//! | `matchcache:<input>` | the positive and negative cache of the stream matcher |
//! | `match:generation:<input>` | the input's pass counter the matcher cache ages by |
//! | `state:generation` | the registry's run counter for the age of a sweepable key |
//! | `state:seen` | the last-seen generation of every `inv:`/`match:`/`plan:`/`numbering:` key |
//! | `aliases` | user team aliases |
//! | `corrections` | the streams of an input pinned to an event, or to "ignore" |
//! | `update:fingerprint` | the lifecycle-window signature of the last task run |
//! | `numbering:<kind>:<binding>` | the numbering layout signature of one destination |
//!
//! Values larger than the host's 1 MiB value limit are split by [`chunk`], which
//! writes an index and numbered slices.

pub mod chunk;
pub mod fingerprint;
pub mod inventory;
pub mod match_cache;
pub mod matches;
pub mod passes;
pub mod plans;
pub mod registry;
pub mod user;

use sha2::{Digest, Sha256};

/// A stable 64-bit digest of `text`: the first eight SHA-256 bytes. Stable
/// across builds, unlike the standard library's randomly keyed hasher, which
/// matters because the matcher's fingerprints persist in KV.
fn stable_hash(text: &str) -> u64 {
    let digest = Sha256::digest(text.as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_be_bytes(bytes)
}

/// A name made safe for a KV key: control characters and the key separator are
/// replaced, and a long name is cut and suffixed with a stable hash so two
/// names that share a prefix stay distinct.
#[must_use]
pub fn key_part(name: &str) -> String {
    let mut cleaned: String = name
        .trim()
        .chars()
        .map(|character| if character.is_control() || character == ':' { '_' } else { character })
        .collect();
    if cleaned.len() > 96 {
        let hash = format!("{:016x}", stable_hash(name));
        let mut cut = 64;
        while !cleaned.is_char_boundary(cut) {
            cut -= 1;
        }
        cleaned.truncate(cut);
        cleaned.push('-');
        cleaned.push_str(&hash);
    }
    if cleaned.is_empty() {
        "unnamed".to_string()
    } else {
        cleaned
    }
}

/// A stable 64-bit hex digest of `text`, for fingerprints that persist in KV.
#[must_use]
pub fn digest(text: &str) -> String { format!("{:016x}", stable_hash(text)) }

/// A deterministic 64-bit id for a name, used by the matcher's fingerprint and
/// its cache generation.
#[must_use]
pub fn stable_id(name: &str) -> i64 {
    // The high bit is cleared so the id stays positive and prints cleanly in
    // reports; the matcher only needs it to be stable.
    (stable_hash(name) & (i64::MAX as u64)) as i64
}

/// A stable `i64` stream id from the inventory key: a numeric provider id keeps
/// its value, anything else hashes.
#[must_use]
pub fn stream_id(key: &str) -> i64 { key.trim().parse::<i64>().unwrap_or_else(|_| stable_id(key)) }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_parts_are_stable_and_collision_safe() {
        assert_eq!(key_part(" Provider A "), "Provider A");
        assert_eq!(key_part("a:b"), "a_b");
        assert_eq!(key_part(""), "unnamed");
        let long = "x".repeat(200);
        let first = key_part(&long);
        let second = key_part(&format!("{long}y"));
        assert!(first.len() <= 82, "a long name is cut, {}", first.len());
        let unicode = "ü".repeat(100);
        let part = key_part(&unicode);
        assert!(part.len() <= 82, "a long unicode name is cut on a character boundary");
        assert!(part.starts_with('ü'));
        assert_ne!(first, second, "a suffix keeps two long names apart");
        assert_eq!(stream_id("123"), 123);
        assert_eq!(stream_id("abc"), stream_id("abc"));
        assert_ne!(stream_id("abc"), stream_id("abd"));
    }
}
