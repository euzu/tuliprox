//! Background `playlist.loaded` runs (`resources.playlist_loaded: background`).
//!
//! Such a plugin only observes what an input loaded, so the update does not wait
//! for it: the host hands over a spool of the scoped items and the update
//! goes on. Per plugin and input at most one run is active. A newer load that
//! arrives meanwhile waits in a single slot and replaces an older waiting one,
//! so a slow plugin always catches up with the latest load and never piles up
//! work.

use std::{
    collections::HashMap,
    future::Future,
    sync::{Arc, Mutex, PoisonError},
};

type Key = (Arc<str>, Arc<str>);

/// The active background runs and the load each one has waiting; `T` is one
/// load (a view of the spooled items).
pub(crate) struct BackgroundLoaded<T> {
    active: Mutex<HashMap<Key, Option<T>>>,
}

impl<T> Default for BackgroundLoaded<T> {
    fn default() -> Self { Self { active: Mutex::default() } }
}

/// Clears the active entry when a run ends without doing so itself (a panic).
struct ActiveGuard<T> {
    queue: Arc<BackgroundLoaded<T>>,
    key: Key,
    finished: bool,
}

impl<T> ActiveGuard<T> {
    /// The run removed its entry itself, under the same lock a submit takes.
    const fn disarm(&mut self) { self.finished = true; }
}

impl<T> Drop for ActiveGuard<T> {
    fn drop(&mut self) {
        if !self.finished {
            self.queue.active.lock().unwrap_or_else(PoisonError::into_inner).remove(&self.key);
        }
    }
}

impl<T: Send + 'static> BackgroundLoaded<T> {
    /// Queues the load `items` of `input` for `plugin`. Starts a run with `run` unless
    /// one is active for the pair; then the items wait for it instead,
    /// replacing an older waiting load.
    pub(crate) fn submit<F, Fut>(self: &Arc<Self>, plugin: Arc<str>, input: Arc<str>, items: T, run: F)
    where
        F: Fn(Arc<str>, Arc<str>, T) -> Fut + Send + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let key = (Arc::clone(&plugin), Arc::clone(&input));
        {
            let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(pending) = active.get_mut(&key) {
                if pending.replace(items).is_some() {
                    log::debug!(
                        "[plugin:{plugin}] playlist.loaded of `{input}`: a newer load replaces the waiting one"
                    );
                }
                return;
            }
            active.insert(key.clone(), None);
        }
        let queue = Arc::clone(self);
        let mut guard = ActiveGuard { queue: Arc::clone(self), key: key.clone(), finished: false };
        tokio::spawn(async move {
            let mut items = items;
            loop {
                run(Arc::clone(&plugin), Arc::clone(&input), items).await;
                let mut active = queue.active.lock().unwrap_or_else(PoisonError::into_inner);
                let Some(next) = active.get_mut(&key).and_then(Option::take) else {
                    active.remove(&key);
                    guard.disarm();
                    break;
                };
                items = next;
            }
        });
    }

    /// Drops the load waiting for `plugin` on `input`, if any: a newer load
    /// had nothing for the plugin, so the waiting one is out of date. A run in
    /// progress goes on.
    pub(crate) fn discard_waiting(&self, plugin: &str, input: &str) {
        let key: Key = (Arc::from(plugin), Arc::from(input));
        let mut active = self.active.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(pending) = active.get_mut(&key) {
            if pending.take().is_some() {
                log::debug!("[plugin:{plugin}] playlist.loaded of `{input}`: a newer empty load drops the waiting one");
            }
        }
    }

    #[cfg(test)]
    fn is_active(&self, plugin: &str, input: &str) -> bool {
        self.active.lock().unwrap_or_else(PoisonError::into_inner).contains_key(&(Arc::from(plugin), Arc::from(input)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::{mpsc, Semaphore};

    /// A run that reports how many items it got and then waits for a permit.
    fn gated(
        seen: mpsc::UnboundedSender<usize>,
        gate: Arc<Semaphore>,
    ) -> impl Fn(Arc<str>, Arc<str>, usize) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send>> + Send + 'static {
        move |_, _, load| {
            let seen = seen.clone();
            let gate = Arc::clone(&gate);
            Box::pin(async move {
                let _ = seen.send(load);
                gate.acquire().await.expect("gate open").forget();
            })
        }
    }

    #[tokio::test]
    async fn a_busy_pair_keeps_only_the_newest_waiting_load() {
        let queue = Arc::new(BackgroundLoaded::<usize>::default());
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        let submit =
            |load| queue.submit(Arc::from("p"), Arc::from("in"), load, gated(seen_tx.clone(), Arc::clone(&gate)));

        submit(1);
        assert_eq!(seen.recv().await, Some(1), "the first load starts at once");
        submit(2);
        submit(3);
        gate.add_permits(1);
        assert_eq!(seen.recv().await, Some(3), "the newest waiting load runs next, the older one is dropped");
        gate.add_permits(1);
        for _ in 0..100 {
            if !queue.is_active("p", "in") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!queue.is_active("p", "in"), "the pair is free once nothing waits");
        assert!(seen.try_recv().is_err(), "no third run");
    }

    #[tokio::test]
    async fn a_newer_empty_load_drops_the_waiting_one() {
        let queue = Arc::new(BackgroundLoaded::<usize>::default());
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        queue.submit(Arc::from("p"), Arc::from("in"), 1, gated(seen_tx.clone(), Arc::clone(&gate)));
        assert_eq!(seen.recv().await, Some(1));
        queue.submit(Arc::from("p"), Arc::from("in"), 2, gated(seen_tx, Arc::clone(&gate)));
        queue.discard_waiting("p", "in");
        gate.add_permits(1);
        for _ in 0..100 {
            if !queue.is_active("p", "in") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!queue.is_active("p", "in"));
        assert!(seen.try_recv().is_err(), "the stale load never runs");
    }

    #[tokio::test]
    async fn pairs_run_independently() {
        let queue = Arc::new(BackgroundLoaded::<usize>::default());
        let (seen_tx, mut seen) = mpsc::unbounded_channel();
        let gate = Arc::new(Semaphore::new(0));
        queue.submit(Arc::from("p"), Arc::from("a"), 1, gated(seen_tx.clone(), Arc::clone(&gate)));
        queue.submit(Arc::from("p"), Arc::from("b"), 2, gated(seen_tx, Arc::clone(&gate)));
        let mut got = vec![seen.recv().await, seen.recv().await];
        got.sort();
        assert_eq!(got, [Some(1), Some(2)], "another input does not wait for a busy one");
        gate.add_permits(2);
    }

    #[tokio::test]
    async fn a_panicking_run_frees_its_pair() {
        let queue = Arc::new(BackgroundLoaded::<usize>::default());
        queue.submit(Arc::from("p"), Arc::from("in"), 1, |_, _, _| async { panic!("guest host bug") });
        for _ in 0..100 {
            if !queue.is_active("p", "in") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert!(!queue.is_active("p", "in"), "a later load can start again");
    }
}
