use std::{
    borrow::{Borrow, ToOwned},
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Weak},
};

/// One lock per key, shared while any caller holds or waits for it.
///
/// A caller keeps the returned `Arc` for as long as its guard lives, so a
/// second caller for the same key receives the same lock. A lock nobody
/// holds may be dropped; its entry then leaves the map on the next call.
/// The registry lock covers only the lookup or insert. It is never held
/// across an await, and a returned lock does not depend on it.
pub struct KeyedLocks<K, L = tokio::sync::Mutex<()>> {
    locks: parking_lot::Mutex<HashMap<K, Weak<L>>>,
}

impl<K, L> KeyedLocks<K, L> {
    #[must_use]
    pub fn new() -> Self { Self { locks: parking_lot::Mutex::new(HashMap::new()) } }
}

impl<K, L> Default for KeyedLocks<K, L> {
    fn default() -> Self { Self::new() }
}

impl<K, L> KeyedLocks<K, L>
where
    L: Default,
{
    /// Returns the lock of `key`, creating it on first use.
    pub fn lock_for<Q>(&self, key: &Q) -> Arc<L>
    where
        K: Borrow<Q> + Eq + Hash,
        Q: ToOwned<Owned = K> + Eq + Hash + ?Sized,
    {
        let mut locks = self.locks.lock();
        locks.retain(|_, lock| lock.strong_count() > 0);
        if let Some(existing) = locks.get(key).and_then(Weak::upgrade) {
            return existing;
        }
        let lock = Arc::new(L::default());
        locks.insert(key.to_owned(), Arc::downgrade(&lock));
        lock
    }
}

#[cfg(test)]
impl<K, L> KeyedLocks<K, L> {
    fn entries(&self) -> usize { self.locks.lock().len() }
}

#[cfg(test)]
mod tests {
    use super::KeyedLocks;
    use std::{path::PathBuf, sync::Arc, time::Duration};

    #[test]
    fn same_key_gives_the_same_lock_while_it_is_held() {
        let locks = KeyedLocks::<String>::new();
        let first = locks.lock_for("alpha");
        let second = locks.lock_for("alpha");
        assert!(Arc::ptr_eq(&first, &second));

        let other = locks.lock_for("beta");
        assert!(!Arc::ptr_eq(&first, &other), "different keys get different locks");
    }

    #[test]
    fn different_keys_are_independent() {
        let locks = KeyedLocks::<String>::default();
        let first = locks.lock_for("alpha");
        let second = locks.lock_for("beta");

        let first_guard = first.try_lock();
        let second_guard = second.try_lock();
        assert!(first_guard.is_ok(), "the first key locks freely");
        assert!(second_guard.is_ok(), "the second key locks while the first is held");
        assert!(locks.lock_for("alpha").try_lock().is_err(), "the first key stays taken");
    }

    #[test]
    fn released_lock_leaves_no_entry_after_the_next_call() {
        let locks = KeyedLocks::<String>::new();
        let first = locks.lock_for("alpha");
        drop(first);

        let replacement = locks.lock_for("alpha");
        assert_eq!(Arc::strong_count(&replacement), 1, "no entry keeps the replacement alive");
        let again = locks.lock_for("alpha");
        assert!(Arc::ptr_eq(&replacement, &again), "the replacement is the live lock of the key");

        drop((replacement, again));
        let _other = locks.lock_for("beta");
        assert_eq!(locks.entries(), 1, "a call for another key removes the entry nobody holds");
    }

    #[test]
    fn borrowed_key_lookup_finds_the_same_lock() {
        let locks = KeyedLocks::<String>::new();
        let from_str = locks.lock_for("alpha");
        let owned = String::from("alpha");
        let from_string = locks.lock_for(&owned);
        assert!(Arc::ptr_eq(&from_str, &from_string));

        let paths = KeyedLocks::<PathBuf>::new();
        let path = PathBuf::from("some").join("file.bin");
        let from_borrowed = paths.lock_for(path.as_path());
        let from_owned = paths.lock_for(&path);
        assert!(Arc::ptr_eq(&from_borrowed, &from_owned));
    }

    #[test]
    fn synchronous_lock_type_works_without_await() {
        let locks = KeyedLocks::<PathBuf, std::sync::Mutex<()>>::new();
        let path = PathBuf::from("retry.db");
        let first = locks.lock_for(path.as_path());
        let _guard = first.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let second = locks.lock_for(path.as_path());
        assert!(Arc::ptr_eq(&first, &second));
        assert!(second.try_lock().is_err(), "the synchronous lock stays taken");
    }

    #[tokio::test]
    async fn waiting_caller_keeps_the_same_lock() {
        let locks = Arc::new(KeyedLocks::<String>::new());
        let held = locks.lock_for("alpha");
        let guard = held.lock().await;

        let (arc_tx, arc_rx) = tokio::sync::oneshot::channel();
        let waiter_locks = Arc::clone(&locks);
        let waiter = tokio::spawn(async move {
            let lock = waiter_locks.lock_for("alpha");
            let _ = arc_tx.send(Arc::clone(&lock));
            let _waiting_guard = lock.lock_owned().await;
        });

        let waiter_lock = arc_rx.await.expect("the waiter reports its lock");
        assert!(Arc::ptr_eq(&waiter_lock, &held), "a waiting caller shares the held lock");
        assert!(!waiter.is_finished(), "the waiter blocks on the held lock");

        drop(guard);
        tokio::time::timeout(Duration::from_secs(5), waiter)
            .await
            .expect("the waiter finishes after release")
            .expect("the waiter task joins");
        drop(waiter_lock);
        drop(held);

        let replacement = locks.lock_for("alpha");
        assert_eq!(Arc::strong_count(&replacement), 1, "the released lock leaves no entry");
    }
}
