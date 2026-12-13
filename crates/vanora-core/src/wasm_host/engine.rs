//! Shared Wasmtime [`Engine`](wasmtime::Engine), background epoch ticker,
//! and content-addressed AOT compilation cache (`.cwasm`).

use std::{
    env::consts::{ARCH, OS},
    fs,
    io::Write as _,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use sha2::{Digest as _, Sha256};
use tempfile::NamedTempFile;
use wasmtime::{Config, Engine, component::Component};

use crate::wasm_host::callbacks::{WasmError, WasmResult};

/// Default epoch tick interval (`10ms`) used for preemptive Wasm guest timeouts.
pub const DEFAULT_EPOCH_TICK_INTERVAL: Duration = Duration::from_millis(10);

/// Pinned Wasmtime crate version folded into the AOT cache key so `.cwasm`
/// artifacts never collide across runtime upgrades.
pub const WASMTIME_CACHE_VERSION: &str = "wasmtime-51.0.1";

/// Outcome of loading a component through the content-addressed AOT disk cache.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CacheStatus {
    /// No `cache_dir` was provided; compiled directly in memory.
    Disabled,
    /// Cache miss: compiled from `.wasm` and wrote `<hash>.cwasm` atomically.
    Miss,
    /// Cache hit: deserialized directly from `<hash>.cwasm`.
    Hit,
    /// Existing `<hash>.cwasm` was corrupted or incompatible; recompiled and healed cache.
    Healed,
}

/// Compiled Wasm component bundled with its cache metadata.
#[derive(Clone)]
pub struct CompiledPlugin {
    pub component: Component,
    pub cache_status: CacheStatus,
    pub cache_path: Option<PathBuf>,
    pub cache_key: String,
}

struct WasmEngineInner {
    engine: Engine,
    tick_interval: Duration,
    stop: Arc<AtomicBool>,
    ticker_thread: Mutex<Option<JoinHandle<()>>>,
}

impl Drop for WasmEngineInner {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self
            .ticker_thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            handle.thread().unpark();
            let _ = handle.join();
        }
    }
}

/// Cheaply cloneable handle to a Wasmtime [`Engine`] configured for Component Model
/// execution and preemptive epoch interruption.
#[derive(Clone)]
pub struct WasmEngine {
    inner: Arc<WasmEngineInner>,
}

impl WasmEngine {
    /// Returns the process-wide shared [`WasmEngine`], lazily starting its `10ms`
    /// background epoch ticker on first access.
    pub fn global() -> &'static Self {
        static GLOBAL_ENGINE: OnceLock<WasmEngine> = OnceLock::new();
        GLOBAL_ENGINE.get_or_init(|| {
            Self::new(DEFAULT_EPOCH_TICK_INTERVAL)
                .expect("failed to initialize global Wasmtime engine")
        })
    }

    /// Creates a new isolated [`WasmEngine`] with a dedicated epoch ticker thread.
    pub fn new(tick_interval: Duration) -> WasmResult<Self> {
        let tick_interval = tick_interval.max(Duration::from_millis(1));
        let mut config = Config::new();
        config.wasm_component_model(true);
        config.epoch_interruption(true);

        let engine = Engine::new(&config).map_err(|err| {
            WasmError::runtime_error(format!("failed to create Wasmtime engine: {err:#}"))
        })?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_for_thread = Arc::clone(&stop);
        let engine_for_thread = engine.clone();

        let ticker = thread::Builder::new()
            .name("vanora-wasm-epoch-ticker".to_owned())
            .spawn(move || {
                while !stop_for_thread.load(Ordering::Acquire) {
                    thread::park_timeout(tick_interval);
                    if stop_for_thread.load(Ordering::Acquire) {
                        break;
                    }
                    engine_for_thread.increment_epoch();
                }
            })
            .map_err(|err| {
                WasmError::runtime_error(format!("failed to spawn Wasm epoch ticker thread: {err}"))
            })?;

        Ok(Self {
            inner: Arc::new(WasmEngineInner {
                engine,
                tick_interval,
                stop,
                ticker_thread: Mutex::new(Some(ticker)),
            }),
        })
    }

    /// Underlying `wasmtime::Engine`.
    pub fn inner_engine(&self) -> &Engine {
        &self.inner.engine
    }

    /// Configured epoch tick interval.
    pub fn tick_interval(&self) -> Duration {
        self.inner.tick_interval
    }

    /// Computes the deterministic SHA-256 hex digest of `(WASMTIME_VERSION, ARCH, OS, wasm_bytes)`.
    pub fn cache_key_for(wasm_bytes: &[u8]) -> String {
        let mut hasher = Sha256::new();
        hasher.update(b"vanora-wasm-aot-v1\0");
        hasher.update(WASMTIME_CACHE_VERSION.as_bytes());
        hasher.update(b"\0");
        hasher.update(ARCH.as_bytes());
        hasher.update(b"\0");
        hasher.update(OS.as_bytes());
        hasher.update(b"\0");
        hasher.update((wasm_bytes.len() as u64).to_le_bytes());
        hasher.update(wasm_bytes);
        let digest = hasher.finalize();

        let mut hex = String::with_capacity(digest.len() * 2);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        hex
    }

    /// Compiles or loads `wasm_bytes` using the optional content-addressed AOT cache directory.
    ///
    /// When `<cache_dir>/<sha256>.cwasm` exists, deserializes it directly; if the cached
    /// artifact is corrupted or incompatible with the current engine, cleanly falls back
    /// to compiling `wasm_bytes` and atomically replaces `<sha256>.cwasm` via temp-file rename.
    pub fn load_component(
        &self,
        wasm_bytes: &[u8],
        cache_dir: Option<&Path>,
    ) -> WasmResult<CompiledPlugin> {
        let cache_key = Self::cache_key_for(wasm_bytes);

        let Some(dir) = cache_dir else {
            let component = self.compile_raw(wasm_bytes)?;
            return Ok(CompiledPlugin {
                component,
                cache_status: CacheStatus::Disabled,
                cache_path: None,
                cache_key,
            });
        };

        let cwasm_path = dir.join(format!("{cache_key}.cwasm"));
        let sha_path = dir.join(format!("{cache_key}.cwasm.sha256"));
        let mut had_corrupt_cache = false;

        if cwasm_path.is_file() {
            let integrity_ok = verify_cwasm_integrity(&cwasm_path, &sha_path);
            if integrity_ok {
                // SAFETY: `cwasm_path` resides in Vanora's managed AOT cache directory, is
                // content-addressed by `(WASMTIME_CACHE_VERSION, ARCH, OS, wasm_bytes)`, has
                // passed SHA-256 verification when `.sha256` is present, and is only ever
                // updated via atomic temp-file rename (never truncated in place).
                match unsafe { Component::deserialize_file(&self.inner.engine, &cwasm_path) } {
                    Ok(component) => {
                        return Ok(CompiledPlugin {
                            component,
                            cache_status: CacheStatus::Hit,
                            cache_path: Some(cwasm_path),
                            cache_key,
                        });
                    }
                    Err(_) => {
                        had_corrupt_cache = true;
                    }
                }
            } else {
                had_corrupt_cache = true;
            }
        }

        let component = self.compile_raw(wasm_bytes)?;
        let _ = write_cwasm_atomically(&component, dir, &cwasm_path, &sha_path);

        Ok(CompiledPlugin {
            component,
            cache_status: if had_corrupt_cache {
                CacheStatus::Healed
            } else {
                CacheStatus::Miss
            },
            cache_path: Some(cwasm_path),
            cache_key,
        })
    }

    fn compile_raw(&self, wasm_bytes: &[u8]) -> WasmResult<Component> {
        Component::new(&self.inner.engine, wasm_bytes).map_err(|err| {
            WasmError::invalid_params(format!("failed to compile Wasm plugin component: {err:#}"))
        })
    }
}

fn verify_cwasm_integrity(cwasm_path: &Path, sha_path: &Path) -> bool {
    let Ok(cwasm_bytes) = fs::read(cwasm_path) else {
        return false;
    };
    if cwasm_bytes.is_empty() {
        return false;
    }
    if let Ok(expected_digest) = fs::read(sha_path) {
        let actual_digest = Sha256::digest(&cwasm_bytes);
        if actual_digest.as_slice() != expected_digest.as_slice() {
            return false;
        }
    }
    true
}

fn write_cwasm_atomically(
    component: &Component,
    dir: &Path,
    cwasm_path: &Path,
    sha_path: &Path,
) -> WasmResult<()> {
    fs::create_dir_all(dir).map_err(|err| {
        WasmError::io_error(format!(
            "failed to create Wasm AOT cache dir {}: {err}",
            dir.display()
        ))
    })?;
    let serialized = component.serialize().map_err(|err| {
        WasmError::runtime_error(format!(
            "failed to serialize compiled Wasm component: {err:#}"
        ))
    })?;
    let digest = Sha256::digest(&serialized);

    let mut temp = NamedTempFile::new_in(dir).map_err(|err| {
        WasmError::io_error(format!(
            "failed to create temporary cache file in {}: {err}",
            dir.display()
        ))
    })?;
    temp.write_all(&serialized).map_err(|err| {
        WasmError::io_error(format!("failed to write temporary cache file: {err}"))
    })?;
    temp.as_file().sync_all().map_err(|err| {
        WasmError::io_error(format!("failed to sync temporary cache file: {err}"))
    })?;
    temp.persist(cwasm_path).map_err(|err| {
        WasmError::io_error(format!(
            "failed to persist Wasm cache {}: {err}",
            cwasm_path.display()
        ))
    })?;

    let mut sha_temp = NamedTempFile::new_in(dir).map_err(|err| {
        WasmError::io_error(format!(
            "failed to create temporary cache checksum file in {}: {err}",
            dir.display()
        ))
    })?;
    sha_temp.write_all(&digest).map_err(|err| {
        WasmError::io_error(format!(
            "failed to write temporary cache checksum file: {err}"
        ))
    })?;
    let _ = sha_temp.persist(sha_path);
    Ok(())
}
