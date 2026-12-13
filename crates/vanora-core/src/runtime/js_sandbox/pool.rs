//! Bounded worker slot pool for QuickJS script runtimes.

use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};

use tokio::{
    sync::oneshot,
    time::{Instant as TokioInstant, sleep_until},
};

use crate::runtime::CancellationToken;

const DEFAULT_SCRIPT_WORKERS: usize = 2;
const MAX_SCRIPT_WORKERS: usize = 16;
pub(crate) const SCRIPT_WORKER_WAIT: Duration = Duration::from_secs(60);

static NEXT_WAITER_ID: AtomicU64 = AtomicU64::new(1);

struct WorkerPoolInner {
    active: usize,
    waiters: VecDeque<(u64, oneshot::Sender<WorkerSlot>)>,
}

impl WorkerPoolInner {
    const fn new() -> Self {
        Self {
            active: 0,
            waiters: VecDeque::new(),
        }
    }
}

pub(crate) struct ScriptWorkerPool {
    env_key: &'static str,
    limit: AtomicUsize,
    inner: Mutex<WorkerPoolInner>,
}

pub(crate) struct WorkerSlot {
    pool: &'static ScriptWorkerPool,
    release_on_drop: bool,
}

impl Drop for WorkerSlot {
    fn drop(&mut self) {
        if self.release_on_drop {
            self.pool.release();
        }
    }
}

struct WaiterGuard {
    pool: &'static ScriptWorkerPool,
    id: u64,
    granted: bool,
}

impl Drop for WaiterGuard {
    fn drop(&mut self) {
        if !self.granted {
            let mut inner = self
                .pool
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.waiters.retain(|(id, _)| *id != self.id);
        }
    }
}

pub(crate) enum WorkerAdmissionError {
    Aborted,
    TimedOut,
}

pub(crate) fn normalize_script_workers(workers: u64) -> usize {
    workers.clamp(1, MAX_SCRIPT_WORKERS as u64) as usize
}

pub(crate) fn parse_script_workers(value: &str) -> Option<usize> {
    value
        .trim()
        .parse::<u64>()
        .ok()
        .map(normalize_script_workers)
}

impl ScriptWorkerPool {
    pub(crate) const fn new(env_key: &'static str) -> Self {
        Self {
            env_key,
            limit: AtomicUsize::new(0),
            inner: Mutex::new(WorkerPoolInner::new()),
        }
    }

    pub(crate) fn set_limit(&self, workers: usize) {
        self.limit
            .store(workers.clamp(1, MAX_SCRIPT_WORKERS), Ordering::Release);
    }

    pub(crate) fn limit(&self) -> usize {
        let configured = self.limit.load(Ordering::Acquire);
        if configured != 0 {
            return configured;
        }
        std::env::var(self.env_key)
            .ok()
            .as_deref()
            .and_then(parse_script_workers)
            .unwrap_or(DEFAULT_SCRIPT_WORKERS)
    }

    pub(crate) async fn acquire(
        &'static self,
        deadline: Option<TokioInstant>,
        cancellation: &CancellationToken,
    ) -> Result<WorkerSlot, WorkerAdmissionError> {
        let (sender, receiver) = oneshot::channel();
        let waiter_id = NEXT_WAITER_ID.fetch_add(1, Ordering::Relaxed);
        {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if inner.active < self.limit() {
                inner.active += 1;
                return Ok(WorkerSlot {
                    pool: self,
                    release_on_drop: true,
                });
            }
            inner.waiters.push_back((waiter_id, sender));
        }
        let mut waiter = WaiterGuard {
            pool: self,
            id: waiter_id,
            granted: false,
        };

        let wait_deadline = deadline.map_or_else(
            || TokioInstant::now() + SCRIPT_WORKER_WAIT,
            |deadline| deadline.min(TokioInstant::now() + SCRIPT_WORKER_WAIT),
        );
        tokio::select! {
            biased;
            _ = cancellation.cancelled() => Err(WorkerAdmissionError::Aborted),
            _ = sleep_until(wait_deadline) => Err(WorkerAdmissionError::TimedOut),
            result = receiver => match result {
                Ok(slot) => {
                    waiter.granted = true;
                    Ok(slot)
                }
                Err(_) => Err(WorkerAdmissionError::TimedOut),
            },
        }
    }

    fn release(&'static self) {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        inner.active = inner.active.saturating_sub(1);
        while inner.active < self.limit() {
            let Some((_, waiter)) = inner.waiters.pop_front() else {
                break;
            };
            inner.active += 1;
            if let Err(mut slot) = waiter.send(WorkerSlot {
                pool: self,
                release_on_drop: true,
            }) {
                slot.release_on_drop = false;
                inner.active -= 1;
            }
        }
    }
}
