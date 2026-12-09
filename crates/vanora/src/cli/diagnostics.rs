//! CLI output for runtime diagnostics. Interactive screens defer it until terminal restoration.

use std::{
    io::{self, Write},
    sync::{Mutex, MutexGuard},
};

use log::{Level, LevelFilter, Log, Metadata, Record};

const MAX_DEFERRED_BYTES: usize = 64 * 1024;

#[derive(Default)]
struct Deferred {
    messages: String,
    omitted: usize,
}

impl Deferred {
    fn write_to_stderr(self) {
        let mut stderr = io::stderr().lock();
        let _ = stderr.write_all(self.messages.as_bytes());
        if self.omitted != 0 {
            let _ = writeln!(
                stderr,
                "vanora: omitted {} additional runtime diagnostics while the TUI was open",
                self.omitted
            );
        }
    }
}

struct RuntimeLogger(Mutex<Option<Deferred>>);

static LOGGER: RuntimeLogger = RuntimeLogger(Mutex::new(None));

impl RuntimeLogger {
    fn deferred(&self) -> MutexGuard<'_, Option<Deferred>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Log for RuntimeLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= Level::Info
            && ["vanora::runtime", "vanora_core"]
                .into_iter()
                .any(|prefix| {
                    metadata
                        .target()
                        .strip_prefix(prefix)
                        .is_some_and(|suffix| suffix.is_empty() || suffix.starts_with("::"))
                })
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let message = crate::cli::sanitize_terminal_text(&record.args().to_string());
        let mut deferred = self.deferred();
        if let Some(deferred) = deferred.as_mut() {
            if message.len() < MAX_DEFERRED_BYTES - deferred.messages.len() {
                deferred.messages.push_str(&message);
                deferred.messages.push('\n');
            } else {
                deferred.omitted = deferred.omitted.saturating_add(1);
            }
        } else {
            let _ = writeln!(io::stderr().lock(), "{message}");
        }
    }

    fn flush(&self) {
        if let Some(deferred) = self.deferred().as_mut() {
            std::mem::take(deferred).write_to_stderr();
        }
    }
}

pub(crate) fn install() {
    if log::set_logger(&LOGGER).is_ok() {
        log::set_max_level(LevelFilter::Info);
    }
}

/// Hold this guard around terminal UI calls so stderr never competes with the renderer.
pub(crate) struct DeferRuntimeDiagnostics;

impl DeferRuntimeDiagnostics {
    pub(crate) fn begin() -> Self {
        *LOGGER.deferred() = Some(Deferred::default());
        Self
    }
}

impl Drop for DeferRuntimeDiagnostics {
    fn drop(&mut self) {
        if let Some(deferred) = LOGGER.deferred().take() {
            deferred.write_to_stderr();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_runtime_targets_keep_the_original_diagnostic_level_filter() {
        let enabled = |target, level| {
            LOGGER.enabled(&Metadata::builder().target(target).level(level).build())
        };
        assert!(enabled("vanora::runtime", Level::Info));
        assert!(enabled("vanora::runtime::provider", Level::Warn));
        assert!(enabled("vanora_core::provider", Level::Info));
        assert!(!enabled("vanora::runtime::provider", Level::Debug));
        assert!(!enabled("vanora::runtime_helpers", Level::Warn));
        assert!(!enabled("vanora::server", Level::Info));
    }
}
