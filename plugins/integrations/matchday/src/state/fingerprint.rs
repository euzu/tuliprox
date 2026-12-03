//! Stored signatures of the last run.
//!
//! After a cache refresh, the task compares the set of events whose create
//! window has opened, or whose delete time has passed, with the lifecycle
//! signature. A change asks the host for a playlist update; an unchanged set
//! stays quiet. The reconciler stores the numbering settings' layout signature
//! under its own key, so a changed layout arms a one-shot re-layout.

use super::chunk;

const KEY: &str = "update:fingerprint";

/// The stored signature under `key`.
pub fn load_at(key: &str) -> Result<Option<String>, String> { chunk::load(key) }

/// Replaces the signature under `key`.
pub fn store_at(key: &str, fingerprint: &str) -> Result<(), String> { chunk::store(key, &fingerprint.to_string()) }

/// The stored lifecycle signature.
pub fn load() -> Result<Option<String>, String> { load_at(KEY) }

/// Replaces the stored lifecycle signature.
pub fn store(fingerprint: &str) -> Result<(), String> { store_at(KEY, fingerprint) }

/// Removes the stored lifecycle signature, so the next run always asks for an update.
pub fn clear() -> Result<(), String> { chunk::delete(KEY) }

#[cfg(test)]
mod tests {
    use super::*;
    use tuliprox_plugin_sdk::mock;

    #[test]
    fn a_fingerprint_round_trips() {
        mock::reset();
        mock::set_now(1_000);
        assert_eq!(load().expect("an absent fingerprint reads"), None);
        store("abc").expect("the mock store accepts it");
        assert_eq!(load().expect("the fingerprint reads").as_deref(), Some("abc"));
        clear().expect("the mock store deletes");
        assert_eq!(load().expect("the cleared fingerprint reads"), None);
    }

    #[test]
    fn a_keyed_signature_is_independent_of_the_lifecycle_one() {
        mock::reset();
        mock::set_now(1_000);
        store("lifecycle").expect("the mock store accepts it");
        store_at("numbering:input:Provider A", "layout").expect("the mock store accepts it");
        assert_eq!(load().expect("the lifecycle signature reads").as_deref(), Some("lifecycle"));
        assert_eq!(
            load_at("numbering:input:Provider A").expect("the numbering signature reads").as_deref(),
            Some("layout")
        );
        store_at("numbering:input:Provider A", "layout-2").expect("the mock store replaces it");
        assert_eq!(
            load_at("numbering:input:Provider A").expect("the replaced signature reads").as_deref(),
            Some("layout-2")
        );
        assert_eq!(load().expect("the lifecycle signature is untouched").as_deref(), Some("lifecycle"));
    }
}
