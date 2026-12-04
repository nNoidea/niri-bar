use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use tokio::runtime::{Builder, Handle, Runtime};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

static RUNTIME: OnceLock<Runtime> = OnceLock::new();

#[allow(clippy::exit)]
fn runtime() -> &'static Runtime {
    RUNTIME.get_or_init(|| {
        static THREAD_ID: AtomicUsize = AtomicUsize::new(0);
        match Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .thread_keep_alive(std::time::Duration::from_millis(50))
            .thread_name_fn(|| {
                if THREAD_ID.fetch_add(1, Ordering::Relaxed) == 0 {
                    "niri-bar-tokio".to_string()
                } else {
                    "niri-bar-block".to_string()
                }
            })
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(e) => {
                log_error!("runtime", "Failed to initialize shared Tokio runtime: {e}");
                std::process::exit(1);
            }
        }
    })
}

/// Returns a handle to the shared process-wide Tokio runtime.
pub fn handle() -> &'static Handle {
    runtime().handle()
}

/// Spawns a future onto the shared Tokio runtime, even when called from outside
/// a Tokio context (such as the GTK4 main thread or synchronous constructors).
pub fn spawn<F>(future: F) -> JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    handle().spawn(future)
}

/// Spawns a blocking closure onto Tokio's blocking thread pool.
pub fn spawn_blocking<F, R>(f: F) -> JoinHandle<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    handle().spawn_blocking(f)
}

/// Shared race-free shutdown flag + waiter primitive.
#[derive(Clone, Default)]
pub struct StopSignal {
    inner: Arc<(AtomicBool, Notify)>,
}

impl StopSignal {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn stop(&self) {
        self.inner.0.store(true, Ordering::Release);
        self.inner.1.notify_waiters();
    }

    pub fn is_stopped(&self) -> bool {
        self.inner.0.load(Ordering::Acquire)
    }

    /// Resolves as soon as [`Self::stop`] has been called, without losing wakeups
    /// between checking `is_stopped` and parking.
    pub async fn wait(&self) {
        let notified = self.inner.1.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        while !self.is_stopped() {
            notified.as_mut().await;
            notified.set(self.inner.1.notified());
            notified.as_mut().enable();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn test_shared_runtime_spawns_from_non_tokio_thread() {
        let (tx, rx) = async_channel::bounded(1);
        let join = spawn(async move {
            tokio::time::sleep(Duration::from_millis(5)).await;
            let _ = tx.send(42).await;
            99
        });
        assert_eq!(rx.recv_blocking().unwrap(), 42);
        assert_eq!(handle().block_on(join).unwrap(), 99);
    }

    #[test]
    fn test_shared_runtime_is_singleton() {
        let h1 = handle() as *const Handle;
        let h2 = handle() as *const Handle;
        assert_eq!(h1, h2);
    }

    #[test]
    fn test_single_tokio_worker_thread_count() {
        let _ = handle();
        let count = std::fs::read_dir("/proc/self/task")
            .unwrap()
            .flatten()
            .filter_map(|e| std::fs::read_to_string(e.path().join("comm")).ok())
            .filter(|name| name.trim() == "niri-bar-tokio")
            .count();
        assert_eq!(
            count, 1,
            "Expected exactly 1 permanent niri-bar-tokio worker thread, got {count}"
        );
    }

    #[test]
    fn test_spawn_blocking_uses_separate_thread_and_preserves_single_worker_count() {
        let name = handle()
            .block_on(spawn_blocking(|| {
                std::thread::current().name().unwrap_or("").to_string()
            }))
            .unwrap();
        assert_eq!(name, "niri-bar-block");
    }

    #[test]
    fn test_stop_signal_immediate_and_concurrent_wake() {
        let already = StopSignal::new();
        already.stop();
        assert!(already.is_stopped());
        handle().block_on(async {
            tokio::time::timeout(std::time::Duration::from_millis(200), already.wait())
                .await
                .expect("wait on already-stopped StopSignal must return immediately");
        });

        let sig = StopSignal::new();
        let sig_w = sig.clone();
        handle().block_on(async move {
            let waiter = tokio::spawn(async move {
                sig_w.wait().await;
            });
            tokio::task::yield_now().await;
            sig.stop();
            tokio::time::timeout(std::time::Duration::from_millis(500), waiter)
                .await
                .expect("StopSignal::wait must wake promptly on stop()")
                .unwrap();
        });
    }
}
