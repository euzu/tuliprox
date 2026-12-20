//! Single-writer, many-reader fan-out over a bounded ring.
//!
//! The writer never blocks: a write only takes a short lock, appends one
//! chunk, evicts the oldest chunks past capacity, and wakes readers. A
//! reader that falls behind the retained window gets a lagged error and its
//! stream ends; readers never slow the writer down.
//!
//! Each chunk carries a sequence number and an optional tag. Later stages
//! stamp the tag with the current track title so receivers can switch
//! metadata at the exact chunk where the audio switches.

use std::{
    collections::VecDeque,
    sync::{Arc, Mutex, MutexGuard},
};
use tokio::sync::Notify;

/// Metadata every reader sees with a chunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkMeta {
    pub seq: u64,
    pub tag: Option<String>,
}

/// One fan-out chunk: metadata plus payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk<T> {
    pub seq: u64,
    pub tag: Option<String>,
    pub data: T,
}

impl<T> Chunk<T> {
    pub fn meta(&self) -> ChunkMeta { ChunkMeta { seq: self.seq, tag: self.tag.clone() } }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum FanoutError {
    #[error("fan-out reader lagged behind the retained window")]
    Lagged,
}

struct State<T> {
    chunks: VecDeque<Chunk<T>>,
    next_seq: u64,
    capacity: usize,
    closed: bool,
}

struct Inner<T> {
    state: Mutex<State<T>>,
    notify: Notify,
}

impl<T> Inner<T> {
    fn lock(&self) -> MutexGuard<'_, State<T>> {
        // Critical sections are a few queue operations and never span an
        // await, so a std mutex keeps writes synchronous. A poisoned lock
        // still holds a consistent queue, so recover the guard.
        match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        }
    }
}

impl<T> std::fmt::Debug for Inner<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RingFanoutInner").finish_non_exhaustive()
    }
}

/// The shared fan-out handle. Clone it per writer task; all clones write to
/// the same ring and each chunk still gets one sequence number.
pub struct RingFanout<T: Clone> {
    inner: Arc<Inner<T>>,
}

impl<T: Clone> Clone for RingFanout<T> {
    fn clone(&self) -> Self { Self { inner: Arc::clone(&self.inner) } }
}

impl<T: Clone> RingFanout<T> {
    pub fn new(capacity_chunks: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                state: Mutex::new(State {
                    chunks: VecDeque::new(),
                    next_seq: 0,
                    capacity: capacity_chunks.max(1),
                    closed: false,
                }),
                notify: Notify::new(),
            }),
        }
    }

    /// Appends one chunk and returns its sequence number. Never waits for
    /// readers; chunks past capacity evict the oldest retained chunk.
    pub fn write(&self, data: T, tag: Option<String>) -> u64 {
        let seq = {
            // The lock is held only for the append and eviction, never
            // across an await, so writers cannot stall on readers.
            let mut state = self.inner.lock();
            let seq = state.next_seq;
            state.next_seq += 1;
            state.chunks.push_back(Chunk { seq, tag, data });
            while state.chunks.len() > state.capacity {
                state.chunks.pop_front();
            }
            seq
        };
        self.inner.notify.notify_waiters();
        seq
    }

    /// Subscribes a reader starting `lead_chunks` before the head, clamped
    /// to the retained window. A lead of 0 joins at the live edge.
    pub fn subscribe(&self, lead_chunks: usize) -> FanoutReader<T> {
        let state = self.inner.lock();
        let oldest = state.chunks.front().map_or(state.next_seq, |chunk| chunk.seq);
        let cursor = state.next_seq.saturating_sub(lead_chunks as u64).max(oldest);
        FanoutReader { inner: Arc::clone(&self.inner), cursor }
    }

    pub fn subscribe_live(&self) -> FanoutReader<T> { self.subscribe(0) }

    /// Ends the stream after the retained chunks drain. Later writes still
    /// append but no new reader can miss the close signal.
    pub fn close(&self) {
        {
            let mut state = self.inner.lock();
            state.closed = true;
        }
        self.inner.notify.notify_waiters();
    }

    pub fn next_seq(&self) -> u64 { self.inner.lock().next_seq }

    pub fn oldest_seq(&self) -> u64 {
        let state = self.inner.lock();
        state.chunks.front().map_or(state.next_seq, |chunk| chunk.seq)
    }

    pub fn capacity(&self) -> usize { self.inner.lock().capacity }

    pub fn same_ring(&self, other: &Self) -> bool { Arc::ptr_eq(&self.inner, &other.inner) }

    pub fn is_closed(&self) -> bool { self.inner.lock().closed }
}

/// One reader cursor into the ring.
pub struct FanoutReader<T: Clone> {
    inner: Arc<Inner<T>>,
    cursor: u64,
}

impl<T: Clone> FanoutReader<T> {
    pub fn cursor(&self) -> u64 { self.cursor }

    /// Waits for the next chunk. Returns `None` once the fan-out is closed
    /// and drained, and [`FanoutError::Lagged`] when the cursor fell behind
    /// the retained window.
    pub async fn recv(&mut self) -> Result<Option<Chunk<T>>, FanoutError> {
        loop {
            let notified = self.inner.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let state = self.inner.lock();
                let oldest = state.chunks.front().map_or(state.next_seq, |chunk| chunk.seq);
                if self.cursor < oldest {
                    return Err(FanoutError::Lagged);
                }
                if self.cursor < state.next_seq {
                    let offset = usize::try_from(self.cursor - oldest).unwrap_or(usize::MAX);
                    if let Some(chunk) = state.chunks.get(offset) {
                        let chunk = chunk.clone();
                        self.cursor += 1;
                        return Ok(Some(chunk));
                    }
                    return Err(FanoutError::Lagged);
                }
                if state.closed {
                    return Ok(None);
                }
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn reader_receives_sequence_and_tag() {
        let fanout = RingFanout::new(4);
        let mut reader = fanout.subscribe_live();
        assert_eq!(fanout.write("one".to_string(), Some("t1".into())), 0);
        assert_eq!(fanout.write("two".to_string(), None), 1);
        let first = reader.recv().await.unwrap().unwrap();
        assert_eq!(first.seq, 0);
        assert_eq!(first.tag.as_deref(), Some("t1"));
        assert_eq!(first.data, "one");
        assert_eq!(first.meta(), ChunkMeta { seq: 0, tag: Some("t1".into()) });
        let second = reader.recv().await.unwrap().unwrap();
        assert_eq!((second.seq, second.data.as_str()), (1, "two"));
    }

    #[tokio::test]
    async fn slow_reader_lags_exactly_when_window_passes_it() {
        let fanout = RingFanout::new(4);
        let mut reader = fanout.subscribe_live();
        for i in 0..4 {
            fanout.write(i, None);
        }
        // Exactly capacity chunks retained: seq 0 is still readable.
        let first = reader.recv().await.unwrap().unwrap();
        assert_eq!(first.data, 0);
        // Push the window past a fresh reader sitting at seq 0.
        let mut lagging = fanout.subscribe(4);
        assert_eq!(lagging.cursor(), 0);
        fanout.write(4, None);
        assert_eq!(fanout.oldest_seq(), 1);
        assert_eq!(lagging.recv().await, Err(FanoutError::Lagged));
        // The reader that kept up is unaffected.
        assert_eq!(reader.recv().await.unwrap().unwrap().data, 1);
    }

    #[tokio::test]
    async fn writer_never_blocks_on_a_reader_that_never_reads() {
        let fanout = RingFanout::new(16);
        let _idle_reader = fanout.subscribe_live();
        let writer_fanout = fanout.clone();
        let write = tokio::spawn(async move {
            for i in 0..10_000u64 {
                writer_fanout.write(i, None);
            }
            writer_fanout.next_seq()
        });
        let written = tokio::time::timeout(Duration::from_secs(5), write).await.unwrap().unwrap();
        assert_eq!(written, 10_000);
    }

    #[tokio::test]
    async fn lead_start_replays_chunks_before_the_head() {
        let fanout = RingFanout::new(8);
        for i in 0..6 {
            fanout.write(i * 10, None);
        }
        let mut reader = fanout.subscribe(3);
        assert_eq!(reader.cursor(), 3);
        let mut seen = Vec::new();
        for _ in 0..3 {
            seen.push(reader.recv().await.unwrap().unwrap().data);
        }
        assert_eq!(seen, vec![30, 40, 50]);
        fanout.write(60, None);
        assert_eq!(reader.recv().await.unwrap().unwrap().data, 60);
    }

    #[tokio::test]
    async fn lead_is_clamped_to_the_retained_window() {
        let fanout = RingFanout::new(2);
        for i in 0..5 {
            fanout.write(i, None);
        }
        let reader = fanout.subscribe(100);
        assert_eq!(reader.cursor(), 3);
    }

    #[tokio::test]
    async fn closed_fanout_drains_then_ends() {
        let fanout = RingFanout::new(4);
        fanout.write(1, None);
        fanout.write(2, None);
        let mut reader = fanout.subscribe(2);
        fanout.close();
        assert_eq!(reader.recv().await.unwrap().unwrap().data, 1);
        assert_eq!(reader.recv().await.unwrap().unwrap().data, 2);
        assert_eq!(reader.recv().await.unwrap(), None);
    }

    #[tokio::test]
    async fn recv_waits_for_the_next_write() {
        let fanout = RingFanout::new(4);
        let mut reader = fanout.subscribe_live();
        let writer = fanout.clone();
        let task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            writer.write(7, Some("late".into()));
            reader.recv().await
        });
        let received = tokio::time::timeout(Duration::from_secs(2), task).await.unwrap().unwrap().unwrap().unwrap();
        assert_eq!((received.seq, received.data, received.tag.as_deref()), (0, 7, Some("late")));
    }
}
