//! Windows sandbox: the broker service that owns the sandbox accounts,
//! workspaces and sessions.
//!
//! Shipped next to `vanora.exe` and built from `agent-sandbox`, so the
//! service always speaks the protocol of the client that `vanora` links.
//! `vanora sandbox install` hands it to the provisioner. Built on Windows only
//! (`agent-sandbox/windows-programs`).

fn main() {
    agent_sandbox::programs::broker::main();
}
