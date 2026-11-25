#![cfg(target_os = "linux")]

use std::process::Command;

#[test]
fn reports_a_missing_wayland_session_bus() {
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

#[test]
#[ignore = "requires dbus-run-session on PATH"]
fn reports_a_missing_wayland_screencast_portal_on_an_available_bus() {
    let directory = tempfile::tempdir().expect("create a test directory");
    let configuration = directory.path().join("session.conf");
    // This private bus has no service directories, so no desktop portal can start.
    std::fs::write(
        &configuration,
        r#"<busconfig>
  <type>session</type>
  <listen>unix:tmpdir=/tmp</listen>
  <policy context="default">
    <allow send_destination="org.freedesktop.DBus"/>
    <allow send_destination="org.freedesktop.portal.Desktop"/>
    <allow receive_sender="org.freedesktop.DBus"/>
  </policy>
</busconfig>"#,
    )
    .expect("write private D-Bus configuration");
    let output = Command::new("dbus-run-session")
        .arg("--config-file")
        .arg(configuration)
        .args(["--", env!("CARGO_BIN_EXE_vanora"), "computer-use", "status"])
        .env("WAYLAND_DISPLAY", "vanora-fixture")
        .env_remove("DISPLAY")
        .env_remove("VANORA_COMPUTER_USE_WAYLAND_VIDEO_DIRECTION")
        .output()
        .expect("run desktop status on a private D-Bus");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("query the Wayland ScreenCast portal"),
        "{stderr}"
    );
    assert!(output.stdout.is_empty());
}
