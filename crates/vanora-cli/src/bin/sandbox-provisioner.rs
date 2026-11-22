//! Windows sandbox: the provisioner that installs, upgrades and removes the
//! service (elevated) and grants tool roots (as the user).
//!
//! Shipped next to `vanora.exe` and built from `agent-sandbox`.
//! `vanora sandbox install` runs it elevated, and `vanora sandbox sync` as
//! you. Built on Windows only (`agent-sandbox/windows-programs`).

fn main() {
    agent_sandbox::programs::provisioner::main();
}
