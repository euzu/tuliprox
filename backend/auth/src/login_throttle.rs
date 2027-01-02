//! Backoff for repeated failed sign-ins.
//!
//! `/auth/token` verifies an argon2 hash and answers 401. Nothing counted how
//! often that happened, so an attacker could work a password list against it as
//! fast as the hash function allows, for as long as they liked. The
//! reverse-proxy rate limiter is opt-in, disabled by default, and applies a
//! single blanket budget to every route - it is not a credential-stuffing
//! control.
//!
//! Two dimensions:
//!
//! * **by client address** - stops one host grinding through a password list.
//! * **by username and client address** - keeps the block on one account after
//!   a sign-in with another account cleared the address.
//!
//! A username alone is no dimension: anyone who knows it could lock its owner
//! out from everywhere.
//!
//! Callers key the address dimension by the trusted client address: the
//! peer address, or the address a trusted proxy reports. A direct peer
//! cannot move into another bucket with forwarding headers. Without a
//! configured `reverse_proxy.trusted_proxies` list, only local peers count
//! as proxies.
//!
//! Player requests carry their password on every call. `guarded_lookup` therefore
//! counts a wrong secret once, however often it is retried, and remembers the
//! credentials that worked from an address, so a working player is not held back
//! by another device behind the same address. Past `MAX_DISTINCT_FAILURES`
//! secrets an account at an address loses that bypass: it would otherwise tell a
//! guesser which secrets work.

use crate::ApiUserAuthError;
use axum::response::IntoResponse;
use dashmap::DashMap;
use std::{
    collections::VecDeque,
    fmt,
    hash::Hash,
    net::{IpAddr, Ipv6Addr},
    time::{Duration, Instant},
};

/// Failures tolerated before backoff starts.
const FREE_ATTEMPTS: u32 = 3;

/// The first backoff, doubling per failure beyond [`FREE_ATTEMPTS`].
const BASE_BACKOFF: Duration = Duration::from_secs(2);

/// Ceiling on a single backoff.
const MAX_BACKOFF: Duration = Duration::from_mins(15);

/// Entries idle for this long are dropped by the sweep.
const IDLE_EVICTION: Duration = Duration::from_hours(1);

/// Most backoff records kept. Past it the idle ones go, then the oldest.
const MAX_ATTEMPT_ENTRIES: usize = 8192;

/// Most working credentials remembered.
const MAX_PROVEN_ENTRIES: usize = 4096;

/// A working credential is forgotten after this long without use.
const PROVEN_IDLE_EVICTION: Duration = Duration::from_hours(24);

/// Wrong secrets remembered per record, so a retry of one of them does not count again.
const REMEMBERED_SECRETS: usize = 16;

/// Distinct secrets an account at an address may fail or be refused with before working credentials stop passing blocks.
const MAX_DISTINCT_FAILURES: u32 = 50;

/// Usernames are stored as digests, so a record has a fixed size.
type Digest = [u8; 32];

/// A keyed digest of a username with its password or token.
type SecretDigest = [u8; 16];

/// Random per process, so a stored digest cannot be checked against guesses.
struct DigestKey([u8; 32]);

impl Default for DigestKey {
    fn default() -> Self { Self(rand::random()) }
}

impl fmt::Debug for DigestKey {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result { formatter.write_str("DigestKey") }
}

/// The bucket of a client address: the IPv4 address, or the /64 of an IPv6 address,
/// because one client usually holds all of it.
pub fn throttle_address(ip: IpAddr) -> String {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.to_string(),
        IpAddr::V6(ip) => format!("{}/64", Ipv6Addr::from_bits(ip.to_bits() & (u128::MAX << 64))),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Key {
    Address(String),
    Account(Digest, String),
}

impl Key {
    fn account(username: &str, client_ip: &str) -> Self {
        Self::Account(blake3::hash(canonical(username).as_bytes()).into(), client_ip.to_string())
    }

    fn exact_account(username: &str, client_ip: &str) -> Self {
        Self::Account(blake3::hash(username.as_bytes()).into(), client_ip.to_string())
    }
}

#[derive(Debug)]
struct Attempts {
    consecutive_failures: u32,
    blocked_until: Option<Instant>,
    last_seen: Instant,
    wrong_secrets: VecDeque<(SecretDigest, bool)>,
}

impl Attempts {
    fn new(now: Instant) -> Self {
        Self { consecutive_failures: 0, blocked_until: None, last_seen: now, wrong_secrets: VecDeque::new() }
    }

    fn is_idle(&self, now: Instant) -> bool { now.saturating_duration_since(self.last_seen) >= IDLE_EVICTION }

    fn is_over_cap(&self, now: Instant) -> bool {
        self.consecutive_failures > MAX_DISTINCT_FAILURES && !self.is_idle(now)
    }

    /// Counts one failure and reports whether it should arm backoff. A secret seen lately
    /// does not count again, except for the first real failed lookup of a secret that was
    /// only refused so far (which arms the block without counting twice toward the cap).
    fn count(&mut self, secret: Option<(SecretDigest, bool)>, now: Instant) -> bool {
        if self.is_idle(now) {
            self.consecutive_failures = 0;
            self.blocked_until = None;
            self.wrong_secrets.clear();
        }
        if let Some((digest, looked_up)) = secret {
            if let Some(seen) = self.wrong_secrets.iter_mut().find(|(known, _)| *known == digest) {
                if seen.1 || !looked_up {
                    return false;
                }
                seen.1 = true;
                self.last_seen = now;
                return true;
            }
            if self.wrong_secrets.len() == REMEMBERED_SECRETS {
                self.wrong_secrets.pop_front();
            }
            self.wrong_secrets.push_back((digest, looked_up));
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        self.last_seen = now;
        true
    }
}

/// Sign-in backoff per address and per account from one address.
#[derive(Debug, Default)]
pub struct LoginThrottle {
    entries: DashMap<Key, Attempts>,
    /// Credentials that worked, per address, with the time of their last use.
    proven: DashMap<(String, SecretDigest), Instant>,
    digest_key: DigestKey,
}

impl LoginThrottle {
    pub fn new() -> Self { Self::default() }

    /// How long the caller must wait, or `None` if it may attempt now.
    ///
    /// Both dimensions are consulted and the longer wait wins.
    pub fn retry_after(&self, username: &str, client_ip: &str) -> Option<Duration> {
        self.retry_after_at(username, client_ip, Instant::now())
    }

    /// Like [`Self::retry_after`], matching `username` case-sensitively.
    pub fn retry_after_exact(&self, username: &str, client_ip: &str) -> Option<Duration> {
        let key = Key::exact_account(username, client_ip);
        self.retry_after_for_key(Some(&key), client_ip, Instant::now())
    }

    fn retry_after_at(&self, username: &str, client_ip: &str, now: Instant) -> Option<Duration> {
        self.retry_after_for(Some(username), client_ip, now)
    }

    fn retry_after_for(&self, username: Option<&str>, client_ip: &str, now: Instant) -> Option<Duration> {
        let account_key = username.map(|user| Key::account(user, client_ip));
        self.retry_after_for_key(account_key.as_ref(), client_ip, now)
    }

    fn retry_after_for_key(&self, account_key: Option<&Key>, client_ip: &str, now: Instant) -> Option<Duration> {
        let address_key = Key::Address(client_ip.to_string());
        std::iter::once(&address_key)
            .chain(account_key)
            .filter_map(|key| self.entries.get(key).and_then(|entry| entry.blocked_until).filter(|until| *until > now))
            .map(|until| until.duration_since(now))
            .max()
    }

    /// Record a rejected attempt and extend the backoff on both dimensions.
    pub fn record_failure(&self, username: &str, client_ip: &str) {
        self.record_failure_at(username, client_ip, Instant::now());
    }

    /// Like [`Self::record_failure`], matching `username` case-sensitively.
    pub fn record_failure_exact(&self, username: &str, client_ip: &str) {
        self.count_failure(Some(Key::exact_account(username, client_ip)), client_ip, None, Instant::now());
    }

    fn record_failure_at(&self, username: &str, client_ip: &str, now: Instant) {
        self.count_failure(Some(Key::account(username, client_ip)), client_ip, None, now);
    }

    fn count_failure(&self, account_key: Option<Key>, client_ip: &str, secret: Option<SecretDigest>, now: Instant) {
        let secret = secret.map(|digest| (digest, true));
        let address_key = Key::Address(client_ip.to_string());
        for key in std::iter::once(address_key).chain(account_key) {
            let mut entry = self.entries.entry(key).or_insert_with(|| Attempts::new(now));
            if entry.count(secret, now) {
                entry.blocked_until = backoff_for(entry.consecutive_failures).map(|wait| now + wait);
            }
        }
        self.sweep(now);
    }

    /// Counts a secret refused by a block towards the cap of its account at that address, whether
    /// it is right or not, so the count tells nothing about it. The block only grows when the cap
    /// is crossed, so a retrying device cannot keep it alive.
    fn count_refused(&self, key: Key, secret: SecretDigest, now: Instant) {
        {
            let mut entry = self.entries.entry(key).or_insert_with(|| Attempts::new(now));
            if entry.count(Some((secret, false)), now) && entry.consecutive_failures == MAX_DISTINCT_FAILURES + 1 {
                entry.blocked_until = Some(now + MAX_BACKOFF);
            }
        }
        self.sweep(now);
    }

    fn secret_digest(&self, username: &str, secret: &str) -> SecretDigest {
        let mut hasher = blake3::Hasher::new_keyed(&self.digest_key.0);
        hasher.update(&(username.len() as u64).to_le_bytes());
        hasher.update(username.as_bytes());
        hasher.update(secret.as_bytes());
        let mut digest = SecretDigest::default();
        hasher.finalize_xof().fill(&mut digest);
        digest
    }

    /// Clear both dimensions. A correct password releases the block of its
    /// address and account immediately.
    pub fn record_success(&self, username: &str, client_ip: &str) {
        self.record_success_key(&Key::account(username, client_ip), client_ip);
    }

    /// Like [`Self::record_success`], matching `username` case-sensitively.
    pub fn record_success_exact(&self, username: &str, client_ip: &str) {
        self.record_success_key(&Key::exact_account(username, client_ip), client_ip);
    }

    fn record_success_key(&self, account_key: &Key, client_ip: &str) {
        self.entries.remove(&Key::Address(client_ip.to_string()));
        self.entries.remove(account_key);
    }

    /// Runs `lookup` behind the backoff and counts only its distinct failures.
    ///
    /// A credential that worked from this address before skips the backoff, unless
    /// its account at that address is over the cap. Token lookups have no account
    /// record and no cap, so proven tokens always pass and refusals do not count.
    /// A success clears nothing: players send their credentials on every request,
    /// so one valid account must not reset the failures of its address.
    pub fn guarded_lookup<T>(
        &self,
        username: &str,
        secret: &str,
        client_ip: &str,
        lookup: impl FnOnce() -> Option<T>,
    ) -> Result<T, ApiUserAuthError> {
        self.guarded_lookup_at(username, secret, client_ip, Instant::now(), lookup)
    }

    /// Like [`Self::guarded_lookup`] for high-entropy player tokens without a username.
    pub fn guarded_token_lookup<T>(
        &self,
        token: &str,
        client_ip: &str,
        lookup: impl FnOnce() -> Option<T>,
    ) -> Result<T, ApiUserAuthError> {
        self.guarded_token_lookup_at(token, client_ip, Instant::now(), lookup)
    }

    fn guarded_lookup_at<T>(
        &self,
        username: &str,
        secret: &str,
        client_ip: &str,
        now: Instant,
        lookup: impl FnOnce() -> Option<T>,
    ) -> Result<T, ApiUserAuthError> {
        self.guarded_lookup_inner(Some(username), secret, client_ip, now, lookup)
    }

    fn guarded_token_lookup_at<T>(
        &self,
        token: &str,
        client_ip: &str,
        now: Instant,
        lookup: impl FnOnce() -> Option<T>,
    ) -> Result<T, ApiUserAuthError> {
        self.guarded_lookup_inner(None, token, client_ip, now, lookup)
    }

    fn guarded_lookup_inner<T>(
        &self,
        username: Option<&str>,
        secret: &str,
        client_ip: &str,
        now: Instant,
        lookup: impl FnOnce() -> Option<T>,
    ) -> Result<T, ApiUserAuthError> {
        let digest = self.secret_digest(username.unwrap_or(""), secret);
        let credential = (client_ip.to_string(), digest);
        let account_key = username.map(|user| Key::exact_account(user, client_ip));

        let is_over_cap =
            account_key.as_ref().is_some_and(|key| self.entries.get(key).is_some_and(|entry| entry.is_over_cap(now)));
        let is_proven = !is_over_cap
            && self
                .proven
                .get(&credential)
                .is_some_and(|last_use| now.saturating_duration_since(*last_use) < PROVEN_IDLE_EVICTION);
        if !is_proven {
            if let Some(retry_after) = self.retry_after_for_key(account_key.as_ref(), client_ip, now) {
                let retry_after = if let Some(key) = account_key.as_ref() {
                    self.count_refused(key.clone(), digest, now);
                    self.retry_after_for_key(Some(key), client_ip, now).unwrap_or(retry_after)
                } else {
                    retry_after
                };
                return Err(ApiUserAuthError::Throttled(retry_after));
            }
        }

        if let Some(found) = lookup() {
            // Most requests only refresh their record, which cannot grow the map.
            if self.proven.insert(credential, now).is_none() {
                self.sweep_proven(now);
            }
            return Ok(found);
        }
        self.proven.remove(&credential);
        self.count_failure(account_key, client_ip, Some(digest), now);
        Err(ApiUserAuthError::AuthFailed)
    }

    /// Keeps the backoff records bounded, whatever number of names and addresses a caller tries.
    fn sweep(&self, now: Instant) {
        if self.entries.len() <= MAX_ATTEMPT_ENTRIES {
            return;
        }
        self.entries.retain(|_, entry| now.saturating_duration_since(entry.last_seen) < IDLE_EVICTION);
        // Running blocks and records over the cap go last.
        evict_lowest(&self.entries, MAX_ATTEMPT_ENTRIES / 4 * 3, |entry| {
            let is_held = entry.blocked_until.is_some_and(|until| until > now) || entry.is_over_cap(now);
            (is_held, entry.last_seen)
        });
    }

    fn sweep_proven(&self, now: Instant) {
        if self.proven.len() <= MAX_PROVEN_ENTRIES {
            return;
        }
        self.proven.retain(|_, last_use| now.saturating_duration_since(*last_use) < PROVEN_IDLE_EVICTION);
        evict_lowest(&self.proven, MAX_PROVEN_ENTRIES / 4 * 3, |last_use| *last_use);
    }
}

/// Removes the lowest ranked records until `keep` are left.
fn evict_lowest<K, V, R>(map: &DashMap<K, V>, keep: usize, rank: impl Fn(&V) -> R)
where
    K: Clone + Eq + Hash,
    R: Ord,
{
    let excess = map.len().saturating_sub(keep);
    if excess == 0 {
        return;
    }
    let mut ranked: Vec<(R, K)> = map.iter().map(|record| (rank(record.value()), record.key().clone())).collect();
    ranked.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    for (_, key) in ranked.into_iter().take(excess) {
        map.remove(&key);
    }
}

/// The 429 answer of a throttled sign-in.
pub fn too_many_attempts(retry_after: Duration) -> axum::response::Response {
    let seconds = retry_after.as_secs().max(1);
    (axum::http::StatusCode::TOO_MANY_REQUESTS, [(axum::http::header::RETRY_AFTER, seconds.to_string())])
        .into_response()
}

/// The backoff after `failures` consecutive rejections, or `None` while the
/// caller is still inside the free allowance.
fn backoff_for(failures: u32) -> Option<Duration> {
    let over = failures.checked_sub(FREE_ATTEMPTS)?;
    if over == 0 {
        return None;
    }
    // `over - 1` doublings: the first backoff past the allowance is BASE.
    let doublings = (over - 1).min(u32::BITS - 1);
    Some(BASE_BACKOFF.saturating_mul(1u32 << doublings).min(MAX_BACKOFF))
}

/// Web login matches usernames case-insensitively, so its throttle folds case
/// to keep `Alice` and `alice` in one budget; player accounts are case-sensitive
/// and use exact keys.
fn canonical(username: &str) -> String { username.trim().to_ascii_lowercase() }

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_free_allowance_is_not_throttled() {
        let throttle = LoginThrottle::new();
        let now = Instant::now();
        for _ in 0..FREE_ATTEMPTS {
            throttle.record_failure_at("alice", "10.0.0.1", now);
        }
        assert!(throttle.retry_after_at("alice", "10.0.0.1", now).is_none());
    }

    #[test]
    fn backoff_starts_after_the_allowance_and_doubles() {
        assert_eq!(backoff_for(FREE_ATTEMPTS), None);
        assert_eq!(backoff_for(FREE_ATTEMPTS + 1), Some(BASE_BACKOFF));
        assert_eq!(backoff_for(FREE_ATTEMPTS + 2), Some(BASE_BACKOFF * 2));
        assert_eq!(backoff_for(FREE_ATTEMPTS + 3), Some(BASE_BACKOFF * 4));
    }

    #[test]
    fn backoff_is_capped() {
        assert_eq!(backoff_for(u32::MAX), Some(MAX_BACKOFF));
        assert_eq!(backoff_for(FREE_ATTEMPTS + 40), Some(MAX_BACKOFF));
    }

    #[test]
    fn a_blocked_caller_is_told_how_long_to_wait() {
        let throttle = LoginThrottle::new();
        let now = Instant::now();
        for _ in 0..=FREE_ATTEMPTS {
            throttle.record_failure_at("alice", "10.0.0.1", now);
        }
        assert_eq!(throttle.retry_after_at("alice", "10.0.0.1", now), Some(BASE_BACKOFF));
        // ...and is free again once it has elapsed.
        assert!(throttle.retry_after_at("alice", "10.0.0.1", now + BASE_BACKOFF).is_none());
    }

    #[test]
    fn failures_from_one_address_do_not_block_the_account_elsewhere() {
        let throttle = LoginThrottle::new();
        let now = Instant::now();
        for _ in 0..=FREE_ATTEMPTS {
            throttle.record_failure_at("admin", "198.51.100.7", now);
        }
        assert_eq!(throttle.retry_after_at("admin", "198.51.100.7", now), Some(BASE_BACKOFF));
        assert_eq!(throttle.retry_after_at("admin", "203.0.113.8", now), None);
    }

    #[test]
    fn a_correct_password_clears_the_block() {
        let throttle = LoginThrottle::new();
        let now = Instant::now();
        for _ in 0..=FREE_ATTEMPTS {
            throttle.record_failure_at("alice", "10.0.0.1", now);
        }
        assert!(throttle.retry_after_at("alice", "10.0.0.1", now).is_some());
        throttle.record_success("alice", "10.0.0.1");
        assert!(throttle.retry_after_at("alice", "10.0.0.1", now).is_none());
    }

    #[test]
    fn usernames_are_matched_case_insensitively() {
        let throttle = LoginThrottle::new();
        let now = Instant::now();
        for _ in 0..=FREE_ATTEMPTS {
            throttle.record_failure_at("Alice", "10.0.0.1", now);
        }
        // A sign-in with another account clears the address, not the account.
        throttle.record_success("bob", "10.0.0.1");
        assert_eq!(throttle.retry_after_at("alice", "10.0.0.1", now), Some(BASE_BACKOFF));
        assert_eq!(throttle.retry_after_at("carol", "10.0.0.1", now), None);
    }

    #[test]
    fn ipv6_addresses_are_bucketed_by_their_prefix() {
        let bucket = |ip: &str| throttle_address(ip.parse().unwrap());
        assert_eq!(bucket("2001:db8:1:2::1"), "2001:db8:1:2::/64");
        assert_eq!(bucket("2001:db8:1:2:ffff:ffff:ffff:ffff"), "2001:db8:1:2::/64");
        assert_eq!(bucket("2001:db8:1:3::1"), "2001:db8:1:3::/64");
        assert_eq!(bucket("203.0.113.7"), "203.0.113.7");
        assert_eq!(bucket("::ffff:203.0.113.7"), "203.0.113.7");
    }

    #[test]
    fn an_idle_record_starts_over() {
        let throttle = LoginThrottle::new();
        let now = Instant::now();
        for _ in 0..FREE_ATTEMPTS {
            throttle.record_failure_at("alice", "10.0.0.1", now);
        }
        let later = now + IDLE_EVICTION;
        throttle.record_failure_at("alice", "10.0.0.1", later);
        assert_eq!(throttle.retry_after_at("alice", "10.0.0.1", later), None);
    }

    fn attempt(throttle: &LoginThrottle, now: Instant, secret: &str, works: bool) -> Result<(), ApiUserAuthError> {
        throttle.guarded_lookup_at("alice", secret, "10.0.0.1", now, || works.then_some(()))
    }

    #[test]
    fn a_proven_credential_passes_until_it_stops_working() {
        let throttle = LoginThrottle::new();
        let now = Instant::now();
        assert!(attempt(&throttle, now, "right", true).is_ok());
        for secret in ["w1", "w2", "w3", "w4"] {
            assert!(matches!(attempt(&throttle, now, secret, false), Err(ApiUserAuthError::AuthFailed)));
        }
        let unproven = attempt(&throttle, now, "other", true);
        assert!(matches!(unproven, Err(ApiUserAuthError::Throttled(wait)) if wait == BASE_BACKOFF));
        assert!(attempt(&throttle, now, "right", true).is_ok());
        // The password changed: the old one counts as a failure and is held back like any other.
        assert!(matches!(attempt(&throttle, now, "right", false), Err(ApiUserAuthError::AuthFailed)));
        assert!(matches!(attempt(&throttle, now, "right", false), Err(ApiUserAuthError::Throttled(_))));
    }

    #[test]
    fn only_distinct_wrong_secrets_count() {
        let throttle = LoginThrottle::new();
        let now = Instant::now();
        for _ in 0..100 {
            assert!(matches!(attempt(&throttle, now, "old", false), Err(ApiUserAuthError::AuthFailed)));
        }
        assert_eq!(throttle.retry_after_at("alice", "10.0.0.1", now), None);
        for secret in ["w1", "w2", "w3"] {
            assert!(matches!(attempt(&throttle, now, secret, false), Err(ApiUserAuthError::AuthFailed)));
        }
        assert_eq!(throttle.retry_after_at("alice", "10.0.0.1", now), Some(BASE_BACKOFF));
    }

    #[test]
    fn the_wrong_secret_cap_ends_the_bypass_until_the_record_expires() {
        let throttle = LoginThrottle::new();
        let now = Instant::now();
        assert!(attempt(&throttle, now, "right", true).is_ok());
        for index in 0..50 {
            assert!(attempt(&throttle, now, &format!("wrong{index}"), false).is_err());
        }
        assert!(attempt(&throttle, now, "right", true).is_ok());

        assert!(attempt(&throttle, now, "wrong50", false).is_err());
        let refused = attempt(&throttle, now, "right", true);
        assert!(matches!(refused, Err(ApiUserAuthError::Throttled(wait)) if wait == MAX_BACKOFF));

        let expired = now + IDLE_EVICTION;
        assert!(attempt(&throttle, expired, "w1", false).is_err());
        for secret in ["w2", "w3", "w4"] {
            assert!(attempt(&throttle, expired, secret, false).is_err());
        }
        assert!(attempt(&throttle, expired, "right", true).is_ok());
    }

    #[test]
    fn records_stay_bounded_and_keep_running_blocks() {
        let throttle = LoginThrottle::new();
        let now = Instant::now();
        for _ in 0..=FREE_ATTEMPTS {
            throttle.record_failure_at("admin", "198.51.100.7", now);
        }
        for index in 0..MAX_ATTEMPT_ENTRIES {
            throttle.record_failure_at(&format!("user-{index}"), &format!("address-{index}"), now);
            assert!(throttle.entries.len() <= MAX_ATTEMPT_ENTRIES);
        }
        assert_eq!(throttle.retry_after_at("admin", "198.51.100.7", now), Some(BASE_BACKOFF));

        for index in 0..=MAX_PROVEN_ENTRIES {
            let found = throttle.guarded_lookup_at("alice", "right", &format!("address-{index}"), now, || Some(()));
            assert!(found.is_ok());
        }
        assert_eq!(throttle.proven.len(), MAX_PROVEN_ENTRIES / 4 * 3);
    }

    fn assert_auth_failed<T: fmt::Debug>(result: &Result<T, ApiUserAuthError>) {
        assert!(matches!(result, Err(ApiUserAuthError::AuthFailed)), "expected AuthFailed, got {result:?}");
    }

    fn assert_throttled<T: fmt::Debug>(result: &Result<T, ApiUserAuthError>, expected: Duration) {
        assert!(
            matches!(result, Err(ApiUserAuthError::Throttled(wait)) if *wait == expected),
            "expected Throttled({expected:?}), got {result:?}"
        );
    }

    #[test]
    fn replaying_refused_secrets_after_expiry_counts_and_reblocks() {
        let throttle = LoginThrottle::new();
        let t0 = Instant::now();
        let lookups = std::cell::Cell::new(0_u32);
        let check = |user: &str, secret: &str, ip: &str, now: Instant, works: bool| {
            throttle.guarded_lookup_at(user, secret, ip, now, || {
                lookups.set(lookups.get() + 1);
                works.then_some(())
            })
        };

        // Block 10.0.0.1 via alice.
        for index in 0..=FREE_ATTEMPTS {
            assert_auth_failed(&check("alice", &format!("w{index}"), "10.0.0.1", t0, false));
        }
        assert_eq!(lookups.get(), 4);

        // Spray 16 new (user, secret) pairs while blocked; none may run lookup().
        for index in 0..REMEMBERED_SECRETS {
            assert_throttled(
                &check(&format!("spray{index}"), &format!("p{index}"), "10.0.0.1", t0, false),
                BASE_BACKOFF,
            );
        }
        assert_eq!(lookups.get(), 4);

        // After expiry, only the first replayed pair runs lookup() and re-arms the block.
        let t1 = t0 + BASE_BACKOFF;
        assert_auth_failed(&check("spray0", "p0", "10.0.0.1", t1, false));
        assert_eq!(lookups.get(), 5);
        assert_throttled(&check("spray1", "p1", "10.0.0.1", t1, false), BASE_BACKOFF * 2);
        assert_eq!(lookups.get(), 5);

        // Same-account replay: carol accumulates 6 refused secrets while 10.0.0.2 is blocked by bob.
        let lookups_before = lookups.get();
        for index in 0..=FREE_ATTEMPTS {
            assert_auth_failed(&check("bob", &format!("b{index}"), "10.0.0.2", t0, false));
        }
        assert_eq!(lookups.get(), lookups_before + 4);
        for index in 0..6 {
            assert_throttled(&check("carol", &format!("c{index}"), "10.0.0.2", t0, false), BASE_BACKOFF);
        }
        assert_eq!(lookups.get(), lookups_before + 4);

        // After address expiry, carol's first replayed secret counts on address (4s) and arms carol (6 -> 8s).
        assert_auth_failed(&check("carol", "c0", "10.0.0.2", t1, false));
        assert_eq!(lookups.get(), lookups_before + 5);

        // Once the 4s address block expires, dave passes while carol remains blocked by her account record.
        let t2 = t1 + BASE_BACKOFF * 2;
        assert_eq!(check("dave", "ok", "10.0.0.2", t2, true).ok(), Some(()));
        assert_throttled(&check("carol", "c1", "10.0.0.2", t2, false), BASE_BACKOFF * 2);
        assert_eq!(lookups.get(), lookups_before + 6);

        // After carol's account block expires, retrying c0 (already looked up) does not count again.
        let t3 = t1 + BASE_BACKOFF * 4;
        assert_auth_failed(&check("carol", "c0", "10.0.0.2", t3, false));
        assert_eq!(throttle.retry_after_at("carol", "10.0.0.2", t3), None);
        assert_auth_failed(&check("carol", "c1", "10.0.0.2", t3, false));
        assert_eq!(throttle.retry_after_at("carol", "10.0.0.2", t3), Some(BASE_BACKOFF * 4));
    }

    #[test]
    fn wrong_secret_cap_applies_per_account_not_per_address() {
        let throttle = LoginThrottle::new();
        let t0 = Instant::now();

        // Proven alice and proven bob share 10.0.0.1.
        assert_eq!(throttle.guarded_lookup_at("alice", "alice-pass", "10.0.0.1", t0, || Some(())).ok(), Some(()));
        assert_eq!(throttle.guarded_lookup_at("bob", "bob-pass", "10.0.0.1", t0, || Some(())).ok(), Some(()));

        for index in 0..=FREE_ATTEMPTS {
            assert_auth_failed(
                &throttle.guarded_lookup_at("alice", &format!("bad{index}"), "10.0.0.1", t0, || None::<()>),
            );
        }
        for index in (FREE_ATTEMPTS + 1)..MAX_DISTINCT_FAILURES {
            assert_throttled(
                &throttle.guarded_lookup_at("alice", &format!("bad{index}"), "10.0.0.1", t0, || None::<()>),
                BASE_BACKOFF,
            );
        }
        assert_eq!(throttle.guarded_lookup_at("alice", "alice-pass", "10.0.0.1", t0, || Some(())).ok(), Some(()));

        // 51st distinct secret ends alice's proven bypass and arms MAX_BACKOFF for alice only.
        assert_throttled(&throttle.guarded_lookup_at("alice", "bad50", "10.0.0.1", t0, || None::<()>), MAX_BACKOFF);
        assert_throttled(&throttle.guarded_lookup_at("alice", "alice-pass", "10.0.0.1", t0, || Some(())), MAX_BACKOFF);
        assert_eq!(throttle.guarded_lookup_at("bob", "bob-pass", "10.0.0.1", t0, || Some(())).ok(), Some(()));

        // On 10.0.0.2, bob has not signed in yet (new device). Attacker exceeds cap for alice.
        assert_eq!(throttle.guarded_lookup_at("alice", "alice-pass", "10.0.0.2", t0, || Some(())).ok(), Some(()));
        for index in 0..=FREE_ATTEMPTS {
            assert_auth_failed(
                &throttle.guarded_lookup_at("alice", &format!("bad{index}"), "10.0.0.2", t0, || None::<()>),
            );
        }
        for index in (FREE_ATTEMPTS + 1)..MAX_DISTINCT_FAILURES {
            assert_throttled(
                &throttle.guarded_lookup_at("alice", &format!("bad{index}"), "10.0.0.2", t0, || None::<()>),
                BASE_BACKOFF,
            );
        }
        assert_throttled(
            &throttle.guarded_lookup_at("alice", &format!("bad{MAX_DISTINCT_FAILURES}"), "10.0.0.2", t0, || None::<()>),
            MAX_BACKOFF,
        );
        assert_throttled(&throttle.guarded_lookup_at("bob", "bob-pass", "10.0.0.2", t0, || Some(())), BASE_BACKOFF);
        let t1 = t0 + BASE_BACKOFF;
        assert_eq!(throttle.guarded_lookup_at("bob", "bob-pass", "10.0.0.2", t1, || Some(())).ok(), Some(()));
        assert_throttled(
            &throttle.guarded_lookup_at("alice", "alice-pass", "10.0.0.2", t1, || Some(())),
            MAX_BACKOFF.saturating_sub(BASE_BACKOFF),
        );
    }

    #[test]
    fn ring_eviction_counts_a_repeated_secret_after_16_others() {
        let throttle = LoginThrottle::new();
        let mut now = Instant::now();

        for index in 0..REMEMBERED_SECRETS {
            if let Some(wait) = throttle.retry_after_at("alice", "10.0.0.1", now) {
                now += wait;
            }
            assert_auth_failed(&attempt(&throttle, now, &format!("s{index}"), false));
        }
        let wait = throttle.retry_after_at("alice", "10.0.0.1", now).expect("blocked after 16 distinct failures");
        now += wait;

        assert_auth_failed(&attempt(&throttle, now, "s0", false));
        assert_eq!(throttle.retry_after_at("alice", "10.0.0.1", now), None);

        assert_auth_failed(&attempt(&throttle, now, "s16", false));
        let wait = throttle.retry_after_at("alice", "10.0.0.1", now).expect("blocked after s16");
        now += wait;

        assert_auth_failed(&attempt(&throttle, now, "s1", false));
        assert_eq!(throttle.retry_after_at("alice", "10.0.0.1", now), None);
        assert_auth_failed(&attempt(&throttle, now, "s0", false));
        assert_eq!(throttle.retry_after_at("alice", "10.0.0.1", now), Some(MAX_BACKOFF));
    }

    #[test]
    fn refusals_do_not_extend_an_active_block() {
        let throttle = LoginThrottle::new();
        let t0 = Instant::now();
        for index in 0..=FREE_ATTEMPTS {
            assert_auth_failed(&attempt(&throttle, t0, &format!("w{index}"), false));
        }
        assert_eq!(throttle.retry_after_at("alice", "10.0.0.1", t0), Some(BASE_BACKOFF));

        let mid = t0 + Duration::from_secs(1);
        for index in 0..10 {
            assert_throttled(&attempt(&throttle, mid, &format!("r{index}"), false), Duration::from_secs(1));
        }
        assert_eq!(throttle.retry_after_at("alice", "10.0.0.1", mid), Some(Duration::from_secs(1)));

        let expired = t0 + BASE_BACKOFF;
        assert_eq!(throttle.retry_after_at("alice", "10.0.0.1", expired), None);
        assert_eq!(attempt(&throttle, expired, "right", true).ok(), Some(()));
    }

    #[test]
    fn wrong_tokens_do_not_trigger_refused_cap_or_block_proven_tokens() {
        let throttle = LoginThrottle::new();
        let t0 = Instant::now();
        let ip = "10.0.0.1";

        assert_eq!(throttle.guarded_token_lookup_at("alice-token", ip, t0, || Some(())).ok(), Some(()));

        for index in 0..=FREE_ATTEMPTS {
            assert_auth_failed(&throttle.guarded_token_lookup_at(&format!("bad-tok-{index}"), ip, t0, || None::<()>));
        }
        for index in (FREE_ATTEMPTS + 1)..60 {
            assert_throttled(
                &throttle.guarded_token_lookup_at(&format!("bad-tok-{index}"), ip, t0, || None::<()>),
                BASE_BACKOFF,
            );
        }

        // Proven token of another user at the same address still passes.
        assert_eq!(throttle.guarded_token_lookup_at("alice-token", ip, t0, || Some(())).ok(), Some(()));
        // Non-proven valid token is blocked while the address block is active, and works after expiry.
        assert_throttled(&throttle.guarded_token_lookup_at("bob-token", ip, t0, || Some(())), BASE_BACKOFF);
        let t1 = t0 + BASE_BACKOFF;
        assert_eq!(throttle.guarded_token_lookup_at("bob-token", ip, t1, || Some(())).ok(), Some(()));

        // 60 actual failed token lookups across windows still do not stop proven tokens.
        let mut now = t1;
        for index in 0..60 {
            if let Some(wait) = throttle.retry_after_at("", ip, now) {
                now += wait;
            }
            assert_auth_failed(&throttle.guarded_token_lookup_at(&format!("fail-tok-{index}"), ip, now, || None::<()>));
        }
        assert_eq!(throttle.guarded_token_lookup_at("alice-token", ip, now, || Some(())).ok(), Some(()));
        assert_throttled(&throttle.guarded_token_lookup_at("carol-token", ip, now, || Some(())), MAX_BACKOFF);
        assert_eq!(throttle.guarded_token_lookup_at("carol-token", ip, now + MAX_BACKOFF, || Some(())).ok(), Some(()));
    }

    #[test]
    fn a_refused_secret_replayed_and_failed_counts_once_toward_the_cap() {
        let throttle = LoginThrottle::new();
        let t0 = Instant::now();
        assert_eq!(attempt(&throttle, t0, "right", true).ok(), Some(()));

        for index in 0..=FREE_ATTEMPTS {
            assert_auth_failed(&attempt(&throttle, t0, &format!("w{index}"), false));
        }
        for index in 0..(MAX_DISTINCT_FAILURES - (FREE_ATTEMPTS + 1)) {
            assert_throttled(&attempt(&throttle, t0, &format!("r{index}"), false), BASE_BACKOFF);
        }
        // 50 distinct wrong/refused secrets total; proven bypass must still hold.
        assert_eq!(attempt(&throttle, t0, "right", true).ok(), Some(()));

        // Replaying one of the last 16 refused secrets after expiry arms the block without
        // counting a second time toward the 50-secret cap.
        let t1 = t0 + BASE_BACKOFF;
        assert_auth_failed(&attempt(&throttle, t1, "r30", false));
        assert_eq!(attempt(&throttle, t1, "right", true).ok(), Some(()));

        // The 51st distinct secret ends the proven bypass.
        assert_throttled(&attempt(&throttle, t1, "r46", false), MAX_BACKOFF);
        assert_throttled(&attempt(&throttle, t1, "right", true), MAX_BACKOFF);
    }

    #[test]
    fn player_lookups_keep_case_sensitive_account_caps_and_blocks() {
        let throttle = LoginThrottle::new();
        let t0 = Instant::now();
        let ip = "player:10.0.0.1";

        assert_eq!(throttle.guarded_lookup_at("Alice", "Alice-pass", ip, t0, || Some(())).ok(), Some(()));

        for index in 0..=FREE_ATTEMPTS {
            assert_auth_failed(&throttle.guarded_lookup_at("alice", &format!("bad{index}"), ip, t0, || None::<()>));
        }
        for index in (FREE_ATTEMPTS + 1)..MAX_DISTINCT_FAILURES {
            assert_throttled(
                &throttle.guarded_lookup_at("alice", &format!("bad{index}"), ip, t0, || None::<()>),
                BASE_BACKOFF,
            );
        }
        assert_throttled(
            &throttle.guarded_lookup_at("alice", &format!("bad{MAX_DISTINCT_FAILURES}"), ip, t0, || None::<()>),
            MAX_BACKOFF,
        );
        // Crossing the cap for `alice` must not end `Alice`'s proven bypass.
        assert_eq!(throttle.guarded_lookup_at("Alice", "Alice-pass", ip, t0, || Some(())).ok(), Some(()));

        // Account block on `alice` after address block expires must not block `Alice`.
        let ip2 = "player:10.0.0.2";
        for index in 0..=FREE_ATTEMPTS {
            assert_auth_failed(&throttle.guarded_lookup_at("carol", &format!("c{index}"), ip2, t0, || None::<()>));
        }
        for index in 0..6 {
            assert_throttled(
                &throttle.guarded_lookup_at("alice", &format!("a{index}"), ip2, t0, || None::<()>),
                BASE_BACKOFF,
            );
        }
        let t1 = t0 + BASE_BACKOFF;
        assert_auth_failed(&throttle.guarded_lookup_at("alice", "a0", ip2, t1, || None::<()>));
        let t2 = t1 + BASE_BACKOFF * 2;
        assert_throttled(&throttle.guarded_lookup_at("alice", "a1", ip2, t2, || None::<()>), BASE_BACKOFF * 2);
        assert_eq!(throttle.guarded_lookup_at("Alice", "Alice-pass", ip2, t2, || Some(())).ok(), Some(()));
    }
}
