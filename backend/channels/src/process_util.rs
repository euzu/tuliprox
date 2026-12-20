//! Shared ffmpeg child-process helpers: the capped stderr tail drain
//! and the stop/done watch pair every pipeline session carries.

use std::sync::{Arc, Mutex};
use tokio::{io::AsyncReadExt, sync::watch, task::JoinHandle};

/// Stderr tail retained per child, for the exit debug line.
pub(crate) const STDERR_CAP: usize = 8 * 1024;

pub(crate) type SharedVec<T> = Arc<Mutex<Vec<T>>>;

pub(crate) fn shared_vec<T>() -> SharedVec<T> { Arc::new(Mutex::new(Vec::new())) }

/// Keeps only the last `STDERR_CAP` bytes of a child stderr stream.
pub(crate) fn append_tail(tail: &mut Vec<u8>, bytes: &[u8]) {
    tail.extend_from_slice(bytes);
    if tail.len() > STDERR_CAP {
        let excess = tail.len() - STDERR_CAP;
        tail.drain(..excess);
    }
}

/// Drains one child stderr into a capped tail buffer on a background
/// task. The task ends when the pipe closes, which is when the child
/// dies; the owner logs the tail at the debug level after the wait.
pub(crate) fn spawn_stderr_drain(mut stderr: tokio::process::ChildStderr) -> (SharedVec<u8>, JoinHandle<()>) {
    let tail: SharedVec<u8> = shared_vec();
    let task_tail = Arc::clone(&tail);
    let handle = tokio::spawn(async move {
        let mut buffer = vec![0u8; 4096];
        loop {
            match stderr.read(&mut buffer).await {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    let mut tail = task_tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    append_tail(&mut tail, &buffer[..count]);
                }
            }
        }
    });
    (tail, handle)
}

/// Logs the last lines of a drained stderr tail at the debug level.
/// `prefix` names the pipeline (`audio`, `tv`, `tv ts`).
pub(crate) fn log_stderr_tail(prefix: &str, role: &str, tail: &SharedVec<u8>) {
    let tail = tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if tail.is_empty() {
        return;
    }
    let text = String::from_utf8_lossy(&tail);
    let joined = text.lines().rev().take(3).collect::<Vec<_>>();
    let joined = joined.into_iter().rev().collect::<Vec<_>>().join(" | ");
    log::debug!("{prefix} {role} stderr: {joined}");
}

/// Stop/done watch pair shared by the pipeline sessions. A stop
/// request sets both watches; `mark_done` sets only the done watch,
/// for a worker that ended on its own.
pub(crate) struct SessionCore {
    stop_tx: watch::Sender<bool>,
    stop_rx: watch::Receiver<bool>,
    done_tx: watch::Sender<bool>,
    done_rx: watch::Receiver<bool>,
}

impl SessionCore {
    pub(crate) fn new() -> Self {
        let (stop_tx, stop_rx) = watch::channel(false);
        let (done_tx, done_rx) = watch::channel(false);
        Self { stop_tx, stop_rx, done_tx, done_rx }
    }

    pub(crate) fn signal_stop(&self) {
        let _ = self.stop_tx.send(true);
        let _ = self.done_tx.send(true);
    }

    pub(crate) fn mark_done(&self) { let _ = self.done_tx.send(true); }

    pub(crate) fn stop_requested(&self) -> bool { *self.stop_rx.borrow() }

    pub(crate) fn done(&self) -> bool { *self.done_rx.borrow() }

    pub(crate) async fn wait_stop(&self) {
        let mut rx = self.stop_rx.clone();
        let _ = rx.wait_for(|&stopped| stopped).await;
    }

    pub(crate) async fn wait_done(&self) {
        let mut rx = self.done_rx.clone();
        let _ = rx.wait_for(|&done| done).await;
    }
}
