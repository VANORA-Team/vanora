//! The Linux sandbox runner shipped next to `vanora`, which builds each
//! command's namespaces.
//!
//! The implementation lives in the vendored Linux backend, reached through
//! `agent-sandbox`, so the runner and the host-side transport always share
//! one protocol. Built on Linux only (`agent-sandbox/linux-programs`).

fn main() {
    std::process::exit(agent_sandbox::programs::runner::main());
}
