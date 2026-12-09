//! A dedicated thread for the RPC request database's writes.
//!
//! Session workers must keep answering controls while slow blocking work, such
//! as image normalization, holds Tokio's blocking pool; a run marker or
//! idempotency mark queued behind that work would stall the worker and every
//! command behind it. The writes fsync, so they must not run on the async
//! threads either. One plain thread that runs them in arrival order gives both,
//! and the process-wide connection already serialized them.

use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{OnceLock, mpsc},
    thread,
};

use anyhow::{Result, anyhow};
use tokio::sync::oneshot;

type Job = Box<dyn FnOnce() + Send>;

static QUEUE: OnceLock<Option<mpsc::Sender<Job>>> = OnceLock::new();

fn queue() -> Option<&'static mpsc::Sender<Job>> {
    QUEUE
        .get_or_init(|| {
            let (sender, receiver) = mpsc::channel::<Job>();
            thread::Builder::new()
                .name("vanora-rpc-store".to_owned())
                .spawn(move || {
                    for job in receiver {
                        job();
                    }
                })
                .ok()
                .map(|_| sender)
        })
        .as_ref()
}

/// Run `job` on the store thread and wait for its result without blocking an
/// async worker. Like `spawn_blocking`, a started job finishes even if the
/// caller stops waiting.
pub(crate) async fn run<T, F>(job: F) -> Result<T>
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    let (reply, result) = oneshot::channel();
    let job: Job = Box::new(move || {
        // A panicking write must not take the thread, and every later write,
        // down with it.
        let _ = reply.send(catch_unwind(AssertUnwindSafe(job)));
    });
    queue()
        .ok_or_else(|| anyhow!("the RPC store thread could not be started"))?
        .send(job)
        .map_err(|_| anyhow!("the RPC store thread stopped"))?;
    match result.await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(anyhow!("an RPC store write panicked")),
        Err(_) => Err(anyhow!("the RPC store thread dropped a write")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The store thread must not depend on Tokio's blocking pool, which slow
    /// work such as image normalization can hold.
    #[test]
    fn writes_finish_while_the_blocking_pool_is_held() {
        tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .expect("build test runtime")
            .block_on(async {
                let (release, blocked) = oneshot::channel::<()>();
                let blocker = tokio::task::spawn_blocking(move || {
                    let _ = blocked.blocking_recv();
                });
                let value = tokio::time::timeout(std::time::Duration::from_secs(5), run(|| 40 + 2))
                    .await
                    .expect("the write is not queued behind the blocking pool")
                    .expect("the write runs");
                assert_eq!(value, 42);
                release.send(()).expect("release the blocking pool");
                blocker.await.expect("join the blocker");
            });
    }

    #[test]
    fn a_panicking_write_reports_an_error_and_keeps_the_thread() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build test runtime")
            .block_on(async {
                let error = run(|| -> u8 { panic!("write failed") })
                    .await
                    .expect_err("the panic becomes an error");
                assert!(error.to_string().contains("panicked"), "{error:#}");
                assert_eq!(run(|| "still running").await.unwrap(), "still running");
            });
    }
}
