//! Opened sandboxes kept between commands.
//!
//! Opening a sandbox is cheap, but the first command in it builds a session:
//! on Windows the broker logs the sandbox account on and prepares a temporary
//! folder, file grants, firewall filters, a desktop and a runner process,
//! which takes more than a tenth of a second for every command. A sandbox
//! keeps its session between commands, so the executor keeps a few idle
//! sandboxes per mode and hands one to each command; parallel commands each
//! take their own, because a sandbox runs one command at a time.
//!
//! Only a sandbox whose last command ended cleanly comes back. A command that
//! was cancelled, failed or timed out releases its session instead, so a
//! session in an unknown state never runs the next command. Idle sandboxes
//! are closed after [`IDLE_LIFETIME`], and when the executor is dropped.

use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, Weak},
    time::{Duration, Instant},
};

use agent_sandbox::Sandbox;
use anyhow::Result;

use crate::permissions::SandboxMode;

/// Idle sandboxes kept per mode. Each holds a broker session, which on
/// Windows keeps a runner process and a logon of the sandbox account.
const MAX_IDLE_PER_MODE: usize = 2;
/// How long an idle sandbox is kept before its session is released.
const IDLE_LIFETIME: Duration = Duration::from_secs(10 * 60);
/// How long a command waits for a sandbox that is being prepared for its
/// mode before it opens one of its own.
const PREPARE_WAIT: Duration = Duration::from_secs(30);
/// How often idle sandboxes are checked for their lifetime.
const REAP_INTERVAL: Duration = Duration::from_secs(60);
/// How often a command waiting for a sandbox checks whether it was
/// cancelled.
const CANCEL_CHECK: Duration = Duration::from_millis(200);

/// The idle sandboxes of one executor.
pub(super) struct SandboxPool {
    state: Mutex<PoolState>,
    changed: Condvar,
}

#[derive(Default)]
struct PoolState {
    idle: Vec<IdleSandbox>,
    /// Modes whose sandbox is being opened and prepared in the background.
    preparing: Vec<SandboxMode>,
    /// The mode commands run in now, once [`SandboxPool::retain_mode`] set
    /// it: a sandbox of another mode that comes back is closed.
    mode: Option<SandboxMode>,
    closed: bool,
}

struct IdleSandbox {
    mode: SandboxMode,
    sandbox: Sandbox,
    since: Instant,
}

impl PoolState {
    fn take_expired(&mut self, now: Instant) -> Vec<Sandbox> {
        let mut expired = Vec::new();
        let mut index = 0;
        while index < self.idle.len() {
            if now.duration_since(self.idle[index].since) >= IDLE_LIFETIME {
                expired.push(self.idle.remove(index).sandbox);
            } else {
                index += 1;
            }
        }
        expired
    }
}

impl SandboxPool {
    pub(super) fn new() -> Arc<Self> {
        let pool = Arc::new(Self {
            state: Mutex::new(PoolState::default()),
            changed: Condvar::new(),
        });
        register_for_reaping(&pool);
        pool
    }

    fn lock(&self) -> MutexGuard<'_, PoolState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// An idle sandbox for `mode`, or one `open` opens. A sandbox being
    /// prepared for `mode` is waited for rather than opening a second one,
    /// since preparing it is what makes the first command slow. `None` when
    /// `cancelled` said yes while waiting.
    pub(super) fn acquire(
        &self,
        mode: SandboxMode,
        cancelled: impl Fn() -> bool,
        open: impl FnOnce() -> Result<Sandbox>,
    ) -> Result<Option<Sandbox>> {
        let deadline = Instant::now() + PREPARE_WAIT;
        let mut state = self.lock();
        loop {
            close_in_background(state.take_expired(Instant::now()));
            if let Some(index) = state.idle.iter().rposition(|idle| idle.mode == mode) {
                return Ok(Some(state.idle.remove(index).sandbox));
            }
            let now = Instant::now();
            if state.closed || !state.preparing.contains(&mode) || now >= deadline {
                break;
            }
            if cancelled() {
                return Ok(None);
            }
            let slice = (deadline - now).min(CANCEL_CHECK);
            state = self
                .changed
                .wait_timeout(state, slice)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(state);
        open().map(Some)
    }

    /// Keeps `sandbox`, whose last command ended cleanly, for the next
    /// command in `mode`, or closes it when enough are kept already.
    pub(super) fn put(&self, mode: SandboxMode, sandbox: Sandbox) {
        let mut state = self.lock();
        let kept = state.idle.iter().filter(|idle| idle.mode == mode).count();
        let stale = state.mode.is_some_and(|current| current != mode);
        if state.closed || stale || kept >= MAX_IDLE_PER_MODE {
            drop(state);
            close_in_background(vec![sandbox]);
            return;
        }
        state.idle.push(IdleSandbox {
            mode,
            sandbox,
            since: Instant::now(),
        });
        drop(state);
        self.changed.notify_all();
    }

    /// Opens and prepares a sandbox for `mode` on a thread of its own, unless
    /// one is kept or being prepared already. `prepare` returns the sandbox
    /// to keep, if any.
    pub(super) fn prepare(
        self: &Arc<Self>,
        mode: SandboxMode,
        prepare: impl FnOnce() -> Option<Sandbox> + Send + 'static,
    ) {
        {
            let mut state = self.lock();
            if state.closed
                || state.preparing.contains(&mode)
                || state.idle.iter().any(|idle| idle.mode == mode)
            {
                return;
            }
            state.preparing.push(mode);
        }
        let marker = PreparingMarker {
            pool: Arc::clone(self),
            mode,
        };
        let spawned = std::thread::Builder::new()
            .name("vanora-sandbox-prepare".to_owned())
            .spawn(move || {
                if let Some(sandbox) = prepare() {
                    marker.pool.put(mode, sandbox);
                }
                drop(marker);
            });
        // A thread that could not start dropped the marker with its closure.
        drop(spawned);
    }

    /// Closes the idle sandboxes of modes other than `mode`, which commands
    /// no longer use.
    pub(super) fn retain_mode(&self, mode: SandboxMode) {
        let mut state = self.lock();
        state.mode = Some(mode);
        let mut other = Vec::new();
        let mut index = 0;
        while index < state.idle.len() {
            if state.idle[index].mode == mode {
                index += 1;
            } else {
                other.push(state.idle.remove(index).sandbox);
            }
        }
        drop(state);
        close_in_background(other);
    }

    /// Whether the pool keeps no sandbox any more: its executor is gone.
    pub(super) fn is_closed(&self) -> bool {
        self.lock().closed
    }

    /// Closes the idle sandboxes whose lifetime ended.
    fn expire(&self) {
        let expired = self.lock().take_expired(Instant::now());
        close_in_background(expired);
    }

    /// Closes every idle sandbox and keeps none from now on.
    pub(super) fn close(&self) {
        let idle = {
            let mut state = self.lock();
            state.closed = true;
            std::mem::take(&mut state.idle)
        };
        self.changed.notify_all();
        close_in_background(idle.into_iter().map(|idle| idle.sandbox).collect());
    }

    #[cfg(test)]
    fn idle_modes(&self) -> Vec<SandboxMode> {
        self.lock().idle.iter().map(|idle| idle.mode).collect()
    }
}

/// Clears its mode's preparing mark when the preparation ends, even by a
/// panic, so commands waiting for it stop waiting.
struct PreparingMarker {
    pool: Arc<SandboxPool>,
    mode: SandboxMode,
}

impl Drop for PreparingMarker {
    fn drop(&mut self) {
        let mut state = self.pool.lock();
        if let Some(index) = state.preparing.iter().position(|mode| *mode == self.mode) {
            state.preparing.remove(index);
        }
        drop(state);
        self.pool.changed.notify_all();
    }
}

/// Closes `sandbox`, which will not run another command, off the caller's
/// thread.
pub(super) fn discard(sandbox: Sandbox) {
    close_in_background(vec![sandbox]);
}

/// Closes `sandboxes` off the caller's thread: closing releases each
/// session, which waits for the broker to clean it up.
fn close_in_background(sandboxes: Vec<Sandbox>) {
    if sandboxes.is_empty() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("vanora-sandbox-close".to_owned())
        .spawn(move || {
            for sandbox in sandboxes {
                let _ = sandbox.close();
            }
        });
    // Without a thread, the sandboxes were dropped with the closure, which
    // closes them too.
    drop(spawned);
}

/// Every live pool, checked by one thread for idle sandboxes past their
/// lifetime.
fn register_for_reaping(pool: &Arc<SandboxPool>) {
    static POOLS: OnceLock<Mutex<Vec<Weak<SandboxPool>>>> = OnceLock::new();
    let pools = POOLS.get_or_init(|| {
        let _ = std::thread::Builder::new()
            .name("vanora-sandbox-reaper".to_owned())
            .spawn(|| {
                loop {
                    std::thread::sleep(REAP_INTERVAL);
                    let live = {
                        let Some(pools) = POOLS.get() else {
                            continue;
                        };
                        let mut pools = pools.lock().unwrap_or_else(PoisonError::into_inner);
                        pools.retain(|pool| pool.strong_count() > 0);
                        pools.iter().filter_map(Weak::upgrade).collect::<Vec<_>>()
                    };
                    for pool in live {
                        pool.expire();
                    }
                }
            });
        Mutex::new(Vec::new())
    });
    pools
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(Arc::downgrade(pool));
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    /// No sandbox can be opened in these tests: an open that is reached
    /// fails, and counts that it was reached.
    fn failing_open(opens: &AtomicUsize) -> impl FnOnce() -> Result<Sandbox> + '_ {
        move || {
            opens.fetch_add(1, Ordering::SeqCst);
            anyhow::bail!("no sandbox in this test")
        }
    }

    fn never() -> bool {
        false
    }

    #[test]
    fn a_command_opens_its_own_sandbox_when_none_is_kept_or_prepared() {
        let pool = SandboxPool::new();
        let opens = AtomicUsize::new(0);
        assert!(
            pool.acquire(SandboxMode::WorkspaceWrite, never, failing_open(&opens))
                .is_err()
        );
        assert_eq!(opens.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_command_cancelled_while_waiting_for_a_preparation_opens_nothing() {
        let pool = SandboxPool::new();
        let (release, released) = std::sync::mpsc::channel::<()>();
        pool.prepare(SandboxMode::WorkspaceWrite, move || {
            let _ = released.recv();
            None
        });
        let opens = AtomicUsize::new(0);
        let asked = AtomicUsize::new(0);
        let acquired = pool.acquire(
            SandboxMode::WorkspaceWrite,
            || asked.fetch_add(1, Ordering::SeqCst) >= 1,
            failing_open(&opens),
        );
        assert!(matches!(acquired, Ok(None)));
        assert_eq!(opens.load(Ordering::SeqCst), 0);
        release.send(()).unwrap();
    }

    #[test]
    fn a_failed_preparation_stops_the_wait_for_it() {
        let pool = SandboxPool::new();
        let (release, released) = std::sync::mpsc::channel::<()>();
        pool.prepare(SandboxMode::ReadOnly, move || {
            let _ = released.recv();
            None
        });
        // A second preparation for the same mode is not started.
        pool.prepare(SandboxMode::ReadOnly, || panic!("prepared twice"));
        let started = Instant::now();
        let waiter = {
            let pool = Arc::clone(&pool);
            std::thread::spawn(move || {
                let opens = AtomicUsize::new(0);
                let _ = pool.acquire(SandboxMode::ReadOnly, never, failing_open(&opens));
                (opens.load(Ordering::SeqCst), Instant::now())
            })
        };
        std::thread::sleep(Duration::from_millis(100));
        let released = Instant::now();
        release.send(()).unwrap();
        let (opens, acquired) = waiter.join().unwrap();
        // The command waited for the preparation, then opened its own.
        assert_eq!(opens, 1);
        assert!(acquired >= released, "{:?}", released - started);
        assert!(acquired - started < PREPARE_WAIT);
    }

    #[test]
    fn a_panicking_preparation_stops_the_wait_for_it() {
        let pool = SandboxPool::new();
        pool.prepare(SandboxMode::WorkspaceWrite, || panic!("preparation failed"));
        let opens = AtomicUsize::new(0);
        let started = Instant::now();
        let _ = pool.acquire(SandboxMode::WorkspaceWrite, never, failing_open(&opens));
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert!(started.elapsed() < PREPARE_WAIT);
    }

    #[test]
    fn a_closed_pool_prepares_nothing_and_waits_for_nothing() {
        let pool = SandboxPool::new();
        pool.close();
        pool.prepare(SandboxMode::WorkspaceWrite, || {
            panic!("prepared after close")
        });
        let opens = AtomicUsize::new(0);
        let _ = pool.acquire(SandboxMode::WorkspaceWrite, never, failing_open(&opens));
        assert_eq!(opens.load(Ordering::SeqCst), 1);
        assert!(pool.idle_modes().is_empty());
    }
}
