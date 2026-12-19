use chrono::Utc;
use shared::utils::{hex_decode, hex_encode};
// `constant_time_eq` lives in `utils::crypto_utils`; re-exported here for the
// authentication call sites that have always used it under this path.
pub use tuliprox_core::utils::constant_time_eq;

// #[derive(Serialize, Deserialize, Debug)]
// struct AccessToken {
//     ts: i64,
//     ttl: i64,
//     sig: String,
// }

/// The capability an access token grants.
///
/// The signed payload used to be `(timestamp, ttl)` and nothing else, so every
/// valid token was valid everywhere a token was accepted - one token minted for
/// any purpose opened all of them. The scope is mixed into the keyed hash, so a
/// token minted for one capability does not verify against another.
///
/// A scope is a compile-time constant, never caller-supplied data: two sides of
/// the same handshake have to agree on the exact bytes or the signature fails,
/// so they must both name the same constant.
pub mod scope {
    /// The internal web player chain: the webplayer and recording stream
    /// entry points, the xtream handler they delegate to, and the
    /// custom-video-stream fallback the stream layer redirects into. One
    /// token travels that whole chain, so it is one scope.
    pub const INTERNAL_PLAYER: &str = "internal-player";
    /// Music playback for one user and one track. The token names the
    /// user and the track it was minted for, so it opens no other track.
    pub const MUSIC_STREAM: &str = "music-stream";
    /// Music cover artwork for one user and one cover. The token names
    /// the user and the cover it was minted for, so it opens no other
    /// cover.
    pub const MUSIC_COVER: &str = "music-cover";
    /// One radio station stream for one user. The token names the
    /// user music key and the station id it was minted for, so it
    /// opens no other station.
    pub const RADIO_STREAM: &str = "radio-stream";
    /// Music playback by an admin on one target. The token names the
    /// admin target subject and the track id it was minted for, so it
    /// opens no other track and no user stream.
    pub const ADMIN_MUSIC_STREAM: &str = "admin-music-stream";
    /// Music cover artwork by an admin on one target.
    pub const ADMIN_MUSIC_COVER: &str = "admin-music-cover";
    /// One radio station stream by an admin on one target.
    pub const ADMIN_RADIO_STREAM: &str = "admin-radio-stream";
    /// TV channel preview stream by an admin in the Web UI.
    pub const ADMIN_TV_PREVIEW: &str = "admin-tv-preview";
}

/// Length of one cover-token bucket in seconds.
const COVER_BUCKET_SECS: i64 = 15 * 60;
/// Cover tokens live for the current bucket plus one more bucket, so a
/// token minted late in a bucket stays valid for at least one bucket.
const COVER_TTL_SECS: u16 = 1_800;

/// TTL for a music stream token: the track duration plus 1800 seconds,
/// clamped to between 3600 and 14400 seconds.
pub fn music_stream_ttl_secs(duration_secs: u32) -> u16 {
    let ttl_secs = duration_secs.saturating_add(1_800).clamp(3_600, 14_400);
    u16::try_from(ttl_secs).unwrap_or(u16::MAX)
}

/// The start of the cover bucket that holds `timestamp`.
fn cover_bucket_start(timestamp: i64) -> i64 { timestamp.saturating_sub(timestamp.rem_euclid(COVER_BUCKET_SECS)) }

/// Append one length-prefixed value, so adjacent values cannot shift
/// bytes between each other without changing the signed payload.
fn push_framed(payload: &mut Vec<u8>, value: &str) {
    let len = u64::try_from(value.len()).unwrap_or(u64::MAX);
    payload.extend_from_slice(&len.to_le_bytes());
    payload.extend_from_slice(value.as_bytes());
}

/// Build the bytes that get signed. Mint and verify must agree exactly.
/// A bound token frames the scope, subject and resource with length
/// prefixes; an unbound token keeps the original plain concatenation.
fn signing_payload(timestamp_bytes: &[u8], ttl_bytes: &[u8], scope: &str, bound: Option<(&str, &str)>) -> Vec<u8> {
    match bound {
        None => {
            let scope_bytes = scope.as_bytes();
            let mut payload = Vec::with_capacity(timestamp_bytes.len() + ttl_bytes.len() + scope_bytes.len());
            payload.extend_from_slice(timestamp_bytes);
            payload.extend_from_slice(ttl_bytes);
            payload.extend_from_slice(scope_bytes);
            payload
        }
        Some((subject, resource)) => {
            let capacity =
                timestamp_bytes.len() + ttl_bytes.len() + 8 + scope.len() + 8 + subject.len() + 8 + resource.len();
            let mut payload = Vec::with_capacity(capacity);
            payload.extend_from_slice(timestamp_bytes);
            payload.extend_from_slice(ttl_bytes);
            push_framed(&mut payload, scope);
            push_framed(&mut payload, subject);
            push_framed(&mut payload, resource);
            payload
        }
    }
}

fn mint_access_token(
    secret: &[u8; 32],
    ttl_secs: u16,
    scope: &str,
    bound: Option<(&str, &str)>,
    timestamp: i64,
) -> String {
    let timestamp_bytes = timestamp.to_le_bytes();
    let ttl_secs_bytes = ttl_secs.to_le_bytes();
    let hash = blake3::keyed_hash(secret, &signing_payload(&timestamp_bytes, &ttl_secs_bytes, scope, bound));
    let signature = hex_encode(hash.as_bytes());
    format!("{}{}{signature}", hex_encode(&timestamp_bytes), hex_encode(&ttl_secs_bytes))
}

pub fn create_access_token(secret: &[u8; 32], ttl_secs: u16, scope: &str) -> String {
    create_access_token_at(secret, ttl_secs, scope, Utc::now().timestamp())
}

fn create_access_token_at(secret: &[u8; 32], ttl_secs: u16, scope: &str, timestamp: i64) -> String {
    mint_access_token(secret, ttl_secs, scope, None, timestamp)
}

/// Mint a token bound to one subject (the user identity) and one
/// resource (a track or cover id) under `scope`.
pub fn create_bound_access_token(
    secret: &[u8; 32],
    ttl_secs: u16,
    scope: &str,
    subject: &str,
    resource: &str,
) -> String {
    create_bound_access_token_at(secret, ttl_secs, scope, subject, resource, Utc::now().timestamp())
}

fn create_bound_access_token_at(
    secret: &[u8; 32],
    ttl_secs: u16,
    scope: &str,
    subject: &str,
    resource: &str,
    timestamp: i64,
) -> String {
    mint_access_token(secret, ttl_secs, scope, Some((subject, resource)), timestamp)
}

/// Mint a cover token for one subject and resource. The timestamp is
/// floored to its 15-minute bucket, so every mint inside one bucket
/// produces the same token and the URL stays cacheable.
pub fn create_cover_access_token(secret: &[u8; 32], subject: &str, resource: &str) -> String {
    create_cover_access_token_with_scope(secret, scope::MUSIC_COVER, subject, resource)
}

/// Mint a cover token under one caller-named scope. The admin music
/// API passes its own scope, so a user cover token never verifies
/// there and the other way round.
pub fn create_cover_access_token_with_scope(secret: &[u8; 32], scope: &str, subject: &str, resource: &str) -> String {
    create_cover_access_token_at(secret, scope, subject, resource, Utc::now().timestamp())
}

fn create_cover_access_token_at(
    secret: &[u8; 32],
    scope: &str,
    subject: &str,
    resource: &str,
    timestamp: i64,
) -> String {
    create_bound_access_token_at(secret, COVER_TTL_SECS, scope, subject, resource, cover_bucket_start(timestamp))
}

pub fn verify_access_token(token_str: &str, secret: &[u8; 32], scope: &str) -> bool {
    verify_access_token_at(token_str, secret, scope, Utc::now().timestamp())
}

fn verify_access_token_at(token_str: &str, secret: &[u8; 32], scope: &str, current_timestamp: i64) -> bool {
    verify_access_token_inner(token_str, secret, scope, None, current_timestamp)
}

/// Verify a token bound to one subject and resource under `scope`.
pub fn verify_bound_access_token(
    token_str: &str,
    secret: &[u8; 32],
    scope: &str,
    subject: &str,
    resource: &str,
) -> bool {
    verify_bound_access_token_at(token_str, secret, scope, subject, resource, Utc::now().timestamp())
}

fn verify_bound_access_token_at(
    token_str: &str,
    secret: &[u8; 32],
    scope: &str,
    subject: &str,
    resource: &str,
    current_timestamp: i64,
) -> bool {
    verify_access_token_inner(token_str, secret, scope, Some((subject, resource)), current_timestamp)
}

/// Expiry (unix seconds) carried by a token. Parsing only: the
/// caller must have verified the signature first, so the minted
/// timestamp and TTL can be trusted to bound a long-lived
/// response the token opened.
pub fn access_token_expires_at_unix(token_str: &str) -> Option<i64> {
    const TIMESTAMP_END: usize = 16;
    const TTL_END: usize = 20;
    if token_str.len() != 84 || !token_str.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let timestamp_bytes = hex_decode(&token_str[..TIMESTAMP_END]).ok()?;
    let ttl_bytes = hex_decode(&token_str[TIMESTAMP_END..TTL_END]).ok()?;
    if timestamp_bytes.len() != 8 || ttl_bytes.len() != 2 {
        return None;
    }
    let timestamp = i64::from_le_bytes(timestamp_bytes.as_slice().try_into().ok()?);
    let ttl_secs = u16::from_le_bytes(ttl_bytes.as_slice().try_into().ok()?);
    (timestamp != 0).then(|| timestamp.saturating_add(i64::from(ttl_secs)))
}

fn verify_access_token_inner(
    token_str: &str,
    secret: &[u8; 32],
    scope: &str,
    bound: Option<(&str, &str)>,
    current_timestamp: i64,
) -> bool {
    const TOKEN_LEN: usize = 84;
    const TIMESTAMP_END: usize = 16;
    const TTL_END: usize = 20;

    if token_str.len() != TOKEN_LEN {
        return false;
    }
    if !token_str.is_ascii() || !token_str.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return false;
    }

    let timestamp_bytes = hex_decode(&token_str[..TIMESTAMP_END]).unwrap_or_default();
    if timestamp_bytes.len() != 8 {
        return false;
    }

    let timestamp = i64::from_le_bytes(timestamp_bytes.as_slice().try_into().unwrap_or([0; 8]));

    if timestamp == 0 {
        return false;
    }

    let ttl_bytes = hex_decode(&token_str[TIMESTAMP_END..TTL_END]).unwrap_or_default();
    if ttl_bytes.len() != 2 {
        return false;
    }
    let ttl_secs = u16::from_le_bytes(ttl_bytes.as_slice().try_into().unwrap_or([0; 2]));
    let signature = hex_decode(&token_str[TTL_END..]).unwrap_or_default();

    let expected = blake3::keyed_hash(secret, &signing_payload(&timestamp_bytes, &ttl_bytes, scope, bound));
    if !constant_time_eq(expected.as_bytes(), &signature) {
        return false;
    }

    if current_timestamp.saturating_sub(timestamp) > i64::from(ttl_secs) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use crate::access_token::{
        access_token_expires_at_unix, cover_bucket_start, create_access_token_at, create_bound_access_token_at,
        create_cover_access_token_at, music_stream_ttl_secs, scope, verify_access_token, verify_access_token_at,
        verify_bound_access_token_at,
    };
    use std::panic::catch_unwind;

    const SCOPE: &str = scope::INTERNAL_PLAYER;
    const SECRET: &[u8; 32] = b"37c30f739e83ba27b4c17b174c31f3a9";

    #[test]
    fn test_valid_token() {
        let secret = b"37c30f739e83ba27b4c17b174c31f3a9";
        let token = create_access_token_at(secret, 30, SCOPE, 1_700_000_000);
        assert!(verify_access_token_at(token.as_str(), secret, SCOPE, 1_700_000_030));
        assert!(!verify_access_token_at(token.as_str(), secret, SCOPE, 1_700_000_031));
        assert_ne!(token, create_access_token_at(secret, 30, SCOPE, 1_700_000_001));
    }

    #[test]
    fn test_expiry_check_handles_extreme_timestamps_without_overflow() {
        let secret = b"37c30f739e83ba27b4c17b174c31f3a9";
        let token = create_access_token_at(secret, 30, SCOPE, i64::MIN);

        assert!(!verify_access_token_at(&token, secret, SCOPE, i64::MAX));
    }

    #[test]
    fn test_ttl_tampering_invalidates_token() {
        let secret = b"37c30f739e83ba27b4c17b174c31f3a9";
        let token = create_access_token_at(secret, 1, SCOPE, 1_700_000_000);

        let mut tampered = token.clone();
        tampered.replace_range(16..20, "ffff");

        assert!(!verify_access_token(tampered.as_str(), secret, SCOPE));
    }

    #[test]
    fn test_token_does_not_verify_under_a_different_scope() {
        // The point of the scope: a token minted for one capability must not
        // open another. Before this, every valid token was valid everywhere.
        let secret = b"37c30f739e83ba27b4c17b174c31f3a9";
        let token = create_access_token_at(secret, 30, SCOPE, 1_700_000_000);

        assert!(verify_access_token_at(&token, secret, SCOPE, 1_700_000_010));
        assert!(!verify_access_token_at(&token, secret, "some-other-capability", 1_700_000_010));
        assert!(!verify_access_token_at(&token, secret, "", 1_700_000_010));
    }

    #[test]
    fn test_verify_access_token_rejects_non_ascii_without_panicking() {
        let secret = b"37c30f739e83ba27b4c17b174c31f3a9";
        let invalid = "\u{e9}".repeat(84);

        let result = catch_unwind(|| verify_access_token(&invalid, secret, SCOPE));

        assert!(result.is_ok(), "verification should not panic on non-ascii input");
        assert!(!result.unwrap_or(true));
    }

    #[test]
    fn bound_token_verifies_only_for_same_scope_subject_and_resource() {
        let token = create_bound_access_token_at(SECRET, 30, scope::MUSIC_STREAM, "alice", "track-1", 1_700_000_000);
        assert_eq!(token.len(), 84);
        assert!(verify_bound_access_token_at(&token, SECRET, scope::MUSIC_STREAM, "alice", "track-1", 1_700_000_010));
        assert!(!verify_bound_access_token_at(&token, SECRET, scope::MUSIC_COVER, "alice", "track-1", 1_700_000_010));
        assert!(!verify_bound_access_token_at(&token, SECRET, scope::MUSIC_STREAM, "bob", "track-1", 1_700_000_010));
        assert!(!verify_bound_access_token_at(&token, SECRET, scope::MUSIC_STREAM, "alice", "track-2", 1_700_000_010));
        assert!(
            !verify_bound_access_token_at(&token, SECRET, scope::MUSIC_STREAM, "track-1", "alice", 1_700_000_010),
            "swapped subject and resource must not verify"
        );
        assert!(
            !verify_access_token_at(&token, SECRET, scope::MUSIC_STREAM, 1_700_000_010),
            "bound token is not an unbound token"
        );
    }

    #[test]
    fn bound_token_framing_keeps_shifted_subject_and_resource_apart() {
        let token = create_bound_access_token_at(SECRET, 30, scope::MUSIC_STREAM, "ab", "c", 1_700_000_000);
        let shifted = create_bound_access_token_at(SECRET, 30, scope::MUSIC_STREAM, "a", "bc", 1_700_000_000);
        assert_ne!(token, shifted);
        assert!(verify_bound_access_token_at(&token, SECRET, scope::MUSIC_STREAM, "ab", "c", 1_700_000_010));
        assert!(!verify_bound_access_token_at(&token, SECRET, scope::MUSIC_STREAM, "a", "bc", 1_700_000_010));
        assert!(!verify_bound_access_token_at(&shifted, SECRET, scope::MUSIC_STREAM, "ab", "c", 1_700_000_010));
    }

    #[test]
    fn token_expiry_parses_minted_timestamp_plus_ttl() {
        let token = create_bound_access_token_at(SECRET, 30, scope::MUSIC_STREAM, "alice", "track-1", 1_700_000_000);
        assert_eq!(access_token_expires_at_unix(&token), Some(1_700_000_030));
        assert_eq!(access_token_expires_at_unix("not-a-token"), None);
        assert_eq!(access_token_expires_at_unix(&token[..40]), None);
    }

    #[test]
    fn bound_token_expiry_boundary() {
        let token = create_bound_access_token_at(SECRET, 30, scope::MUSIC_STREAM, "alice", "track-1", 1_700_000_000);
        assert!(verify_bound_access_token_at(&token, SECRET, scope::MUSIC_STREAM, "alice", "track-1", 1_700_000_030));
        assert!(!verify_bound_access_token_at(&token, SECRET, scope::MUSIC_STREAM, "alice", "track-1", 1_700_000_031));
    }

    #[test]
    fn music_stream_ttl_clamps_duration_plus_thirty_minutes() {
        assert_eq!(music_stream_ttl_secs(0), 3_600);
        assert_eq!(music_stream_ttl_secs(1_800), 3_600);
        assert_eq!(music_stream_ttl_secs(12_600), 14_400);
        assert_eq!(music_stream_ttl_secs(20_000), 14_400);
    }

    #[test]
    fn cover_tokens_repeat_inside_one_bucket_and_both_verify_at_the_edge() {
        // 1700000100 is a bucket edge: 1888889 * 900.
        let edge = 1_700_000_100_i64;
        assert_eq!(cover_bucket_start(edge - 1), edge - 900);
        assert_eq!(cover_bucket_start(edge), edge);
        let first = create_cover_access_token_at(SECRET, scope::MUSIC_COVER, "alice", "cover-1", edge - 900);
        let same_bucket = create_cover_access_token_at(SECRET, scope::MUSIC_COVER, "alice", "cover-1", edge - 1);
        let next_bucket = create_cover_access_token_at(SECRET, scope::MUSIC_COVER, "alice", "cover-1", edge);
        assert_eq!(first, same_bucket);
        assert_ne!(first, next_bucket);
        assert!(verify_bound_access_token_at(&first, SECRET, scope::MUSIC_COVER, "alice", "cover-1", edge));
        assert!(verify_bound_access_token_at(&next_bucket, SECRET, scope::MUSIC_COVER, "alice", "cover-1", edge));
        assert!(verify_bound_access_token_at(&first, SECRET, scope::MUSIC_COVER, "alice", "cover-1", edge + 900));
        assert!(!verify_bound_access_token_at(&first, SECRET, scope::MUSIC_COVER, "alice", "cover-1", edge + 901));
        assert!(!verify_bound_access_token_at(&first, SECRET, scope::MUSIC_COVER, "bob", "cover-1", edge));
        assert!(!verify_bound_access_token_at(&first, SECRET, scope::MUSIC_STREAM, "alice", "cover-1", edge));
    }
}
