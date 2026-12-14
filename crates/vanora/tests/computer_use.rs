#![cfg(target_os = "linux")]

use std::process::Command;

#[test]
fn linux_reports_a_missing_wayland_session_bus() {
    let directory = tempfile::tempdir().expect("create a test directory");
    let missing_bus = directory.path().join("missing-bus");
    let output = Command::new(env!("CARGO_BIN_EXE_vanora"))
        .args(["computer-use", "status"])
        .env("WAYLAND_DISPLAY", "vanora-fixture")
        .env_remove("VANORA_COMPUTER_USE_WAYLAND_VIDEO_DIRECTION")
        .env(
            "DBUS_SESSION_BUS_ADDRESS",
            format!("unix:path={}", missing_bus.display()),
        )
        .output()
        .expect("run desktop status");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("connect to the Wayland portal session bus"),
        "{stderr}"
    );
}
