//! Command used by IM integration tests to launch the simulated channel.

pub const COMMAND: [&str; 2] = [
    if cfg!(windows) { "python" } else { "python3" },
    concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/echo_adapter.py"
    ),
];
