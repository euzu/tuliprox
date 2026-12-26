//! Revoking tokens that have already been issued.
//!
//! The tokens this server mints are stateless JWTs: once issued, nothing could
//! take one back. A leaked token stayed valid until it expired, and there was
//! no way to end a session, sign a principal out of every device, or respond
//! to a compromise short of rotating the signing secret - which invalidates
//! every session for every principal at once.
//!
//! This is a revocation *watermark* rather than a deny-list of individual
//! tokens: per subject, "everything issued at or before this instant is dead",
//! plus one global watermark for the same statement across all subjects. Two
//! properties fall out of that shape:
//!
//! * it is bounded. A deny-list grows with every revoked token and needs an
//!   expiry sweep to stay finite; a watermark is one timestamp per principal
//!   and one for the server.
//! * it revokes sessions a deny-list cannot name. "Sign out everywhere" and
//!   "revoke everything issued before the breach" do not have a list of token
//!   ids behind them.
//!
//! It costs precision: a watermark cannot revoke one session and spare
//! another issued in the same second. That is the right trade for the thing it
//! is for.
//!
//! Revocations are persisted, because the tokens they revoke survive a
//! restart. An in-memory revocation would be a security control that quietly
//! stops applying the next time the process starts.

use serde::{Deserialize, Serialize};
use shared::model::{Claims, UserId};
use std::{
    collections::HashMap,
    io,
    path::{Path, PathBuf},
};
use tokio::sync::{Mutex, RwLock};
use tuliprox_core::utils::write_file_atomic;

/// The on-disk schema version. Bump when the shape changes.
pub const CURRENT_REVOCATIONS_VERSION: u32 = 1;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PersistedRevocations {
    #[serde(default)]
    pub version: u32,
    /// Per subject: tokens issued at or before this unix second are revoked.
    #[serde(default)]
    pub by_subject: HashMap<String, i64>,
    /// Across every subject. `0` means never.
    #[serde(default)]
    pub global: i64,
    /// The time in the entry of all administrators that only repeats the revocation of a named one for older versions,
    /// see [`TokenRevocations::revoke_administrator_now`]. `0` means none.
    #[serde(default)]
    pub repeats_a_name: i64,
    /// The last revocation that meant all administrators, kept while their entry repeats a named one.
    #[serde(default)]
    pub administrators: i64,
}

impl PersistedRevocations {
    /// The watermark that counts for `subject`.
    ///
    /// An entry of all administrators that only repeats the revocation of a named one does not count for them.
    fn watermark(&self, subject: &UserId) -> Option<i64> {
        let at = *self.by_subject.get(&subject.0)?;
        if subject.is_builtin_admin() && at == self.repeats_a_name {
            return (self.administrators > 0).then_some(self.administrators);
        }
        Some(at)
    }

    /// Moves the watermark of `subject` forward to `at`.
    fn raise(&mut self, subject: &UserId, at: i64) {
        let watermark = self.by_subject.entry(subject.0.clone()).or_insert(at);
        *watermark = (*watermark).max(at);
        if subject.is_builtin_admin() {
            self.administrators = self.administrators.max(at);
        }
    }

    /// Moves the watermark of all administrators to `at` without a meaning for this version.
    fn repeat_for_older_versions(&mut self, at: i64) {
        let shared = UserId::builtin_admin();
        if self.by_subject.get(&shared.0).is_none_or(|current| *current < at) {
            self.administrators = self.watermark(&shared).unwrap_or_default();
            self.by_subject.insert(shared.0, at);
            self.repeats_a_name = at;
        }
    }

    /// `true` when this token has been revoked.
    ///
    /// The comparison is `<=`, not `<`: `iat` has one-second resolution, so a
    /// token minted in the same second as the revocation would otherwise
    /// survive it. Over-revoking by up to a second is the safe direction.
    fn is_revoked(&self, claims: &Claims) -> bool {
        if self.global > 0 && claims.iat <= self.global {
            return true;
        }
        let subject = claims.subject_id.as_ref();
        if subject.and_then(|subject| self.watermark(subject)).is_some_and(|at| claims.iat <= at) {
            return true;
        }
        // All administrators share one subject, so theirs are found by name. A web player that an administrator opened
        // as a user ends with the tokens of either of them. The name in a token is written as it was typed at sign-in.
        let signs_as_admin = subject.is_some_and(UserId::is_builtin_admin);
        let (admin, iat) = match &claims.opened_by {
            Some(opener) => (opener.username.as_str(), opener.iat),
            None if signs_as_admin => (claims.username.as_str(), claims.iat),
            None => return false,
        };
        let admin = UserId::web(admin);
        iat <= self.global && self.global > 0
            || self.by_subject.iter().any(|(revoked, at)| iat <= *at && revoked.eq_ignore_ascii_case(&admin.0))
    }
}

/// Persisted revocation watermarks.
pub struct TokenRevocations {
    state: RwLock<PersistedRevocations>,
    /// Held from the change of the state until it is in the file.
    writing: Mutex<()>,
    path: PathBuf,
}

impl TokenRevocations {
    /// Load from disk, or start empty.
    ///
    /// A file that will not parse is *not* treated as "nothing is revoked" -
    /// that would silently reinstate every revoked session. It is reported, and
    /// the caller decides.
    pub async fn load(path: PathBuf) -> Result<Self, io::Error> {
        match tokio::fs::read(&path).await {
            Ok(bytes) if bytes.is_empty() => {
                Err(io::Error::new(io::ErrorKind::InvalidData, "token revocation file is empty"))
            }
            Ok(bytes) => {
                let mut state: PersistedRevocations = serde_json::from_slice(&bytes)
                    .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
                state.version = CURRENT_REVOCATIONS_VERSION;
                Ok(Self { state: RwLock::new(state), writing: Mutex::default(), path })
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self::empty(path)),
            Err(err) => Err(err),
        }
    }

    /// An empty store that never touches disk until something is revoked.
    pub fn empty(path: PathBuf) -> Self {
        Self {
            state: RwLock::new(PersistedRevocations {
                version: CURRENT_REVOCATIONS_VERSION,
                ..PersistedRevocations::default()
            }),
            writing: Mutex::default(),
            path,
        }
    }

    /// Revoke every token issued for `subject` at or before `at`.
    ///
    /// `at` is normally "now". Watermarks only move forward: a second call
    /// with an earlier instant cannot resurrect sessions the first one killed.
    pub async fn revoke_subject(&self, subject: &UserId, at: i64) -> Result<(), io::Error> {
        self.revoke(|state| state.raise(subject, at)).await
    }

    /// Revoke every token for every subject issued at or before `at`.
    pub async fn revoke_all(&self, at: i64) -> Result<(), io::Error> {
        self.revoke(|state| state.global = state.global.max(at)).await
    }

    /// Revoke every token issued for `subjects` up to this moment.
    ///
    /// The time is taken while nothing is renewed, see [`Self::renew`].
    pub async fn revoke_subjects_now(&self, subjects: &[UserId]) -> Result<(), io::Error> {
        self.revoke(|state| {
            let now = chrono::Utc::now().timestamp();
            for subject in subjects {
                state.raise(subject, now);
            }
        })
        .await
    }

    /// Revoke every token issued for `subjects`, one of which is an administrator, up to this moment.
    ///
    /// Older servers know administrators only by the subject they share and overlook the name. After a return to such
    /// a version all of them have to sign in again, which is better than a revoked one coming back.
    pub async fn revoke_administrator_now(&self, subjects: &[UserId]) -> Result<(), io::Error> {
        self.revoke(|state| {
            let now = chrono::Utc::now().timestamp();
            for subject in subjects {
                state.raise(subject, now);
            }
            state.repeat_for_older_versions(now);
        })
        .await
    }

    /// Revoke every token for every subject issued up to this moment.
    pub async fn revoke_all_now(&self) -> Result<(), io::Error> {
        self.revoke(|state| state.global = state.global.max(chrono::Utc::now().timestamp())).await
    }

    /// One revocation after the other, so that the file ends with the newest state. Reading goes on meanwhile.
    async fn revoke(&self, change: impl FnOnce(&mut PersistedRevocations)) -> Result<(), io::Error> {
        let _writing = self.writing.lock().await;
        let snapshot = {
            let mut state = self.state.write().await;
            change(&mut state);
            state.clone()
        };
        Self::write(&self.path, &snapshot).await
    }

    /// Whether this token has been revoked.
    pub async fn is_revoked(&self, claims: &Claims) -> bool { self.state.read().await.is_revoked(claims) }

    /// Issues the successor of a token with `issue`, unless the token has been revoked.
    ///
    /// No revocation comes between the check and the new token: an earlier one refuses it, a later one has a time that
    /// covers it. `issue` must take the time of the new token itself.
    pub async fn renew<T>(&self, claims: &Claims, issue: impl FnOnce() -> T) -> Option<T> {
        let state = self.state.read().await;
        (!state.is_revoked(claims)).then(issue)
    }

    async fn write(path: &Path, state: &PersistedRevocations) -> Result<(), io::Error> {
        if path.as_os_str().is_empty() {
            // The empty path is the test/no-persistence case.
            return Ok(());
        }
        let bytes = serde_json::to_vec_pretty(state)
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err.to_string()))?;
        write_file_atomic(path, &bytes).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use shared::model::{Opener, PermissionSet, RoleSet, CURRENT_PERMISSION_SCHEMA_VERSION};

    fn claims_for(subject: &str, iat: i64) -> Claims {
        Claims {
            username: "alice".to_string(),
            iss: "tuliprox".to_string(),
            iat,
            exp: iat + 3600,
            roles: RoleSet::new(),
            permissions: PermissionSet::new(),
            pwd_version: 1,
            subject_id: Some(UserId::from(subject)),
            permission_schema_version: CURRENT_PERMISSION_SCHEMA_VERSION,
            opened_by: None,
        }
    }

    #[tokio::test]
    async fn nothing_is_revoked_by_default() {
        let store = TokenRevocations::empty(PathBuf::new());
        assert!(!store.is_revoked(&claims_for("web:alice", 1_000)).await);
    }

    #[tokio::test]
    async fn revoking_a_subject_kills_older_tokens_and_spares_newer_ones() {
        let store = TokenRevocations::empty(PathBuf::new());
        store.revoke_subject(&UserId::from("web:alice"), 1_000).await.expect("revoke");

        assert!(store.is_revoked(&claims_for("web:alice", 999)).await);
        // Same second as the revocation: killed, because `iat` cannot
        // distinguish "just before" from "just after".
        assert!(store.is_revoked(&claims_for("web:alice", 1_000)).await);
        assert!(!store.is_revoked(&claims_for("web:alice", 1_001)).await);
        // Another subject is untouched.
        assert!(!store.is_revoked(&claims_for("web:bob", 999)).await);
    }

    #[tokio::test]
    async fn the_global_watermark_covers_every_subject() {
        let store = TokenRevocations::empty(PathBuf::new());
        store.revoke_all(2_000).await.expect("revoke all");

        assert!(store.is_revoked(&claims_for("web:alice", 1_999)).await);
        assert!(store.is_revoked(&claims_for("api:bob", 2_000)).await);
        assert!(!store.is_revoked(&claims_for("web:alice", 2_001)).await);
    }

    #[tokio::test]
    async fn watermarks_only_move_forward() {
        let store = TokenRevocations::empty(PathBuf::new());
        store.revoke_subject(&UserId::from("web:alice"), 2_000).await.expect("revoke");
        // An earlier revocation must not resurrect what the later one killed.
        store.revoke_subject(&UserId::from("web:alice"), 1_000).await.expect("revoke");
        assert!(store.is_revoked(&claims_for("web:alice", 1_500)).await);

        store.revoke_all(2_000).await.expect("revoke all");
        store.revoke_all(1_000).await.expect("revoke all");
        assert!(store.is_revoked(&claims_for("web:bob", 1_500)).await);
    }

    #[tokio::test]
    async fn a_token_with_no_subject_is_only_caught_by_the_global_watermark() {
        let store = TokenRevocations::empty(PathBuf::new());
        let mut claims = claims_for("web:alice", 1_000);
        claims.subject_id = None;

        store.revoke_subject(&UserId::from("web:alice"), 5_000).await.expect("revoke");
        assert!(!store.is_revoked(&claims).await);

        store.revoke_all(5_000).await.expect("revoke all");
        assert!(store.is_revoked(&claims).await);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_revocation_comes_between_the_check_and_the_new_token() {
        let store = std::sync::Arc::new(TokenRevocations::empty(PathBuf::new()));
        let alice = claims_for("web:alice", 1_000);
        let revoking = std::sync::Arc::clone(&store);
        let renewed = store
            .renew(&alice, || {
                // Revoked by another thread while the new token is made, which takes until the next second.
                let (started, has_started) = std::sync::mpsc::channel();
                let revoking = tokio::spawn(async move {
                    let _ = started.send(());
                    revoking.revoke_subjects_now(&[UserId::from("web:alice")]).await
                });
                has_started.recv_timeout(std::time::Duration::from_secs(10)).expect("the revocation runs");
                std::thread::sleep(std::time::Duration::from_millis(1_100));
                assert!(!revoking.is_finished(), "waits for the new token");
                (revoking, chrono::Utc::now().timestamp())
            })
            .await;
        let (revoking, issued) = renewed.expect("not revoked yet");
        revoking.await.expect("task").expect("revoke");
        assert!(store.is_revoked(&claims_for("web:alice", issued)).await, "covers the token of the renewal");
        assert_eq!(store.renew(&alice, || ()).await, None, "a revoked token has no successor");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn revocations_at_the_same_time_all_reach_the_file() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("token_revocations.json");
        let store = std::sync::Arc::new(TokenRevocations::empty(path.clone()));
        let revoking: Vec<_> = (0..40)
            .map(|number| {
                let store = std::sync::Arc::clone(&store);
                tokio::spawn(async move { store.revoke_subject(&UserId::api(&format!("user{number}")), 1_000).await })
            })
            .collect();
        for task in revoking {
            task.await.expect("task").expect("revoke");
        }
        let loaded = TokenRevocations::load(path).await.expect("load");
        for number in 0..40 {
            assert!(loaded.is_revoked(&claims_for(&format!("api:user{number}"), 1_000)).await, "user{number}");
        }
    }

    #[tokio::test]
    async fn an_older_server_refuses_a_revoked_administrator_too() {
        let store = TokenRevocations::empty(PathBuf::new());
        let shared = UserId::BUILTIN_ADMIN_NAMESPACE;
        store.revoke_subjects_now(&[UserId::web("zoe")]).await.expect("revoke");
        assert_eq!(store.state.read().await.by_subject.get(shared), None, "zoe is no administrator");
        store.revoke_administrator_now(&[UserId::web("bob")]).await.expect("revoke");
        // All an older server compares for the token of an administrator.
        assert!(store.state.read().await.by_subject.contains_key(shared));
        assert!(!store.is_revoked(&claims_for(shared, 1_000)).await, "alice is not signed out by this version");
        let bob = Claims { username: "bob".to_string(), ..claims_for(shared, 1_000) };
        assert!(store.is_revoked(&bob).await);

        let store = TokenRevocations::empty(PathBuf::new());
        store.revoke_subject(&UserId::builtin_admin(), 2_000).await.expect("revoke");
        assert!(store.is_revoked(&claims_for(shared, 2_000)).await, "without a name all administrators are meant");
        assert!(!store.is_revoked(&claims_for(shared, 2_001)).await);
    }

    #[test]
    fn a_named_revocation_never_becomes_one_of_all_administrators() {
        let shared = UserId::builtin_admin();
        let bob = UserId::web("bob");
        let mut state = PersistedRevocations::default();
        state.raise(&bob, 1_000);
        state.repeat_for_older_versions(1_000);
        // Bob is no administrator any more and is revoked again.
        state.raise(&bob, 2_000);
        assert_eq!(state.watermark(&shared), None);

        // One that meant all of them stays in force, whether it came before, in the same second or after.
        state.raise(&shared, 1_000);
        assert_eq!(state.watermark(&shared), Some(1_000));
        state.repeat_for_older_versions(3_000);
        state.repeat_for_older_versions(4_000);
        assert_eq!((state.by_subject[&shared.0], state.watermark(&shared)), (4_000, Some(1_000)));
        state.raise(&shared, 5_000);
        assert_eq!(state.watermark(&shared), Some(5_000));

        // A file written before the entry had this meaning.
        let old: PersistedRevocations =
            serde_json::from_str(r#"{"by_subject":{"builtin:admin":1000}}"#).expect("old file");
        assert_eq!(old.watermark(&shared), Some(1_000));
        let mut newer = old;
        newer.repeat_for_older_versions(2_000);
        assert_eq!(newer.watermark(&shared), Some(1_000));
    }

    #[tokio::test]
    async fn revocations_survive_a_reload() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("revocations.json");

        let store = TokenRevocations::load(path.clone()).await.expect("load");
        store.revoke_subject(&UserId::from("web:alice"), 1_000).await.expect("revoke");

        // The tokens a revocation kills outlive the process that killed them,
        // so the revocation has to as well.
        let reloaded = TokenRevocations::load(path).await.expect("reload");
        assert!(reloaded.is_revoked(&claims_for("web:alice", 999)).await);
    }

    #[tokio::test]
    async fn a_corrupt_file_is_an_error_not_an_empty_store() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("revocations.json");
        tokio::fs::write(&path, b"{ not json").await.expect("write");

        // Reading it as "nothing is revoked" would silently reinstate every
        // revoked session.
        assert!(TokenRevocations::load(path).await.is_err());
    }

    #[tokio::test]
    async fn revoking_an_administrator_ends_their_own_tokens() {
        let store = TokenRevocations::empty(PathBuf::new());
        store.revoke_subject(&UserId::web("Bob"), 1_000).await.expect("revoke");
        let admin = |name: &str, iat| Claims { username: name.to_string(), ..claims_for("builtin:admin", iat) };
        assert!(store.is_revoked(&admin("Bob", 999)).await);
        assert!(store.is_revoked(&admin("bob", 1_000)).await, "as typed at sign-in");
        assert!(!store.is_revoked(&admin("Bob", 1_001)).await, "signed in again");
        assert!(!store.is_revoked(&admin("Alice", 999)).await, "another administrator");
        assert!(!store.is_revoked(&Claims { username: "Bob".to_string(), ..claims_for("api:Bob", 999) }).await);
    }

    #[tokio::test]
    async fn an_opened_player_is_revoked_with_the_admin() {
        let store = TokenRevocations::empty(PathBuf::new());
        // Renewed later than the revocation, but from a sign-in before it.
        let opened = |iat| Claims {
            opened_by: Some(Opener { username: "bob".to_string(), iat }),
            ..claims_for("api:alice", 1_005)
        };
        store.revoke_subject(&UserId::web("bob"), 1_000).await.expect("revoke");
        assert!(store.is_revoked(&opened(1_000)).await);
        assert!(!store.is_revoked(&opened(1_001)).await, "signed in again");
        assert!(!store.is_revoked(&claims_for("api:alice", 1_000)).await);

        let store = TokenRevocations::empty(PathBuf::new());
        store.revoke_all(1_000).await.expect("revoke all");
        assert!(store.is_revoked(&opened(1_000)).await);
        assert!(!store.is_revoked(&opened(1_001)).await);
    }
}
