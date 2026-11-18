//! Entry point for the OS sandbox runner shipped next to `vanora`.
//!
//! The implementation lives in the vendored Linux backend so the runner and
//! the host-side transport always share one protocol.

#[cfg(target_os = "linux")]
fn main() {
    std::process::exit(linux_agent_sandbox::runner::main());
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("linux-sandbox-runner is only available on Linux");
    std::process::exit(78);
}
