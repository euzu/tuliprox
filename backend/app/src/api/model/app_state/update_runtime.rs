//! Threads of their own for playlist updates.
//!
//! Filtering, mapping and sorting a large playlist keeps a core busy for seconds. On the threads of the
//! server that time is missing for the streams. Updates therefore run on a second runtime whose threads,
//! blocking ones included, have a low priority: a stream that has data to send goes first.

use log::{debug, warn};
use std::{
    future::{pending, Future},
    panic::resume_unwind,
    sync::{Mutex, PoisonError},
};
use tokio::runtime::{Builder, Handle, Runtime};
use tokio_util::task::AbortOnDropHandle;

/// Nice value of the update threads. A busy stream thread gets about ten times their share.
#[cfg(any(target_os = "linux", target_os = "android"))]
const UPDATE_NICE: i32 = 10;

static UPDATE_THREADS: UpdateThreads = UpdateThreads::new();

/// Runs `work` on the update threads. Dropping the returned future stops the work.
pub(super) async fn run_on_update_threads<F>(work: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    UPDATE_THREADS.run(work).await
}

/// Runs `work` on `runtime`. Dropping the returned future stops the work, a panic reaches the caller.
pub(super) async fn run_on<F>(runtime: &Handle, work: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match AbortOnDropHandle::new(runtime.spawn(work)).await {
        Ok(output) => output,
        Err(err) => match err.try_into_panic() {
            Ok(panic) => resume_unwind(panic),
            // Stopped with its runtime: the server ends and takes the caller with it.
            Err(_) => pending().await,
        },
    }
}

/// Ends the update threads when the server stops. Writes that already run are finished first.
pub async fn stop_update_threads() { UPDATE_THREADS.stop().await; }

/// Started with the first update and kept: tasks an update leaves behind go on running here.
struct UpdateThreads(Mutex<Threads>);

enum Threads {
    Idle,
    Running(Runtime),
    /// For good: nothing would wait for threads that start after the stop.
    Stopped,
}

impl UpdateThreads {
    const fn new() -> Self { Self(Mutex::new(Threads::Idle)) }

    /// None when the work has to run on the threads of the caller.
    fn handle(&self) -> Option<Handle> {
        let mut threads = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if matches!(*threads, Threads::Idle) {
            let runtime = Builder::new_multi_thread()
                .thread_name("playlist-update")
                .on_thread_start(lower_thread_priority)
                .enable_all()
                .build()
                .inspect_err(|err| warn!("Playlist updates share the threads of the server: {err}"))
                .ok()?;
            *threads = Threads::Running(runtime);
        }
        match &*threads {
            Threads::Running(runtime) => Some(runtime.handle().clone()),
            Threads::Idle | Threads::Stopped => None,
        }
    }

    async fn run<F>(&self, work: F) -> F::Output
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let Some(threads) = self.handle() else { return work.await };
        run_on(&threads, work).await
    }

    async fn stop(&self) {
        let threads = std::mem::replace(&mut *self.0.lock().unwrap_or_else(PoisonError::into_inner), Threads::Stopped);
        // Dropping a runtime waits for its blocking threads, which an async thread must not do.
        if let Err(err) = tokio::task::spawn_blocking(move || drop(threads)).await {
            debug!("Update threads did not end cleanly: {err}");
        }
    }
}

/// Lowers the priority of the calling thread only. Raising the nice value needs no rights.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn lower_thread_priority() {
    // SAFETY: plain system calls without pointers. Linux keeps a nice value per thread, 0 is the calling one.
    let result = unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, UPDATE_NICE) };
    if result != 0 {
        debug!("Update thread keeps its priority: {}", std::io::Error::last_os_error());
    }
}

/// Elsewhere the call would change the whole process, so the threads are only separate.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn lower_thread_priority() {}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[cfg(target_os = "linux")]
    fn nice() -> i32 {
        // SAFETY: plain system call without pointers.
        unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) }
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn update_threads_have_a_low_priority_and_the_caller_keeps_its_own() {
        let before = nice();
        let (worker, blocking) =
            run_on_update_threads(async { (nice(), tokio::task::spawn_blocking(nice).await.unwrap()) }).await;
        assert_eq!((worker, blocking), (UPDATE_NICE.max(before), UPDATE_NICE.max(before)));
        assert_eq!(nice(), before);
    }

    #[tokio::test]
    async fn dropping_the_run_stops_the_work() {
        struct Stopped(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Stopped {
            fn drop(&mut self) {
                if let Some(sender) = self.0.take() {
                    let _ = sender.send(());
                }
            }
        }
        let (sender, stopped) = tokio::sync::oneshot::channel();
        let (started_tx, started) = tokio::sync::oneshot::channel();
        let run = tokio::spawn(run_on_update_threads(async move {
            let _guard = Stopped(Some(sender));
            let _ = started_tx.send(());
            pending::<()>().await;
        }));
        started.await.unwrap();
        run.abort();
        tokio::time::timeout(Duration::from_secs(5), stopped).await.expect("work is stopped").unwrap();
    }

    #[tokio::test]
    async fn stopping_waits_for_a_running_write() {
        let threads = UpdateThreads::new();
        let (started_tx, started) = tokio::sync::oneshot::channel();
        let written = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&written);
        let run = threads.run(async move {
            let write = tokio::task::spawn_blocking(move || {
                let _ = started_tx.send(());
                std::thread::sleep(Duration::from_millis(200));
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            });
            let _ = write.await;
            pending::<()>().await;
        });
        tokio::select! {
            () = run => panic!("the run has no end"),
            () = async {
                started.await.unwrap();
                threads.stop().await;
            } => {}
        }
        assert!(written.load(std::sync::atomic::Ordering::SeqCst), "the write is finished");
    }

    #[tokio::test]
    async fn work_after_the_stop_runs_on_the_threads_of_the_caller() {
        let threads = UpdateThreads::new();
        let caller = Handle::current().id();
        assert_ne!(threads.run(async { Handle::current().id() }).await, caller);
        threads.stop().await;
        assert_eq!(threads.run(async { Handle::current().id() }).await, caller);
        assert!(matches!(*threads.0.lock().unwrap(), Threads::Stopped));
    }

    #[test]
    fn a_write_that_starts_after_the_stop_is_finished_before_the_server_ends() {
        let threads = UpdateThreads::new();
        let written = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&written);
        let (release, released) = std::sync::mpsc::channel::<()>();
        let server = Runtime::new().unwrap();
        server.block_on(async {
            assert!(threads.run(async { true }).await);
            threads.stop().await;
            let (started_tx, started) = tokio::sync::oneshot::channel();
            threads
                .run(async move {
                    // Left behind like a write whose caller is gone.
                    drop(tokio::task::spawn_blocking(move || {
                        let _ = started_tx.send(());
                        let _ = released.recv();
                        flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    }));
                })
                .await;
            started.await.unwrap();
        });
        let (ended_tx, ended) = std::sync::mpsc::channel();
        let ending = std::thread::spawn(move || {
            drop(server);
            let _ = ended_tx.send(());
        });
        assert!(ended.recv_timeout(Duration::from_millis(200)).is_err(), "the server waits for the write");
        release.send(()).unwrap();
        ended.recv_timeout(Duration::from_secs(10)).expect("the server ends after the write");
        ending.join().unwrap();
        assert!(written.load(std::sync::atomic::Ordering::SeqCst), "the write is finished");
    }

    #[tokio::test]
    async fn a_panic_reaches_the_caller() {
        let result = tokio::spawn(run_on_update_threads(async { panic!("broken update") })).await;
        assert!(result.unwrap_err().is_panic());
    }
}
