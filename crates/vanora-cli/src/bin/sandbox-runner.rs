//! Windows sandbox: the runner the broker starts as the sandbox account for
//! each workload.
//!
//! Shipped next to `vanora.exe` and built from `agent-sandbox`, so it always
//! speaks the protocol of the broker built with it. `vanora sandbox install`
//! hands it to the provisioner. Built on Windows only
//! (`agent-sandbox/windows-programs`).

fn main() {
    agent_sandbox::programs::runner::main();
}
