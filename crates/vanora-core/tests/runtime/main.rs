//! Runtime, Durable workflow, session connection, and Wasm host integration tests, built as one binary.
//!
//! Linking these suites once instead of per file avoids duplicate multi-hundred-megabyte test
//! binaries. Keep non-server runtime integration tests under `tests/runtime/` and register them here.

mod durable_agent;
mod durable_workflow;
mod session_connect;
mod wasm_host_integration;
