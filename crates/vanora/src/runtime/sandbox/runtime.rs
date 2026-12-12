//! Distribution targets used in sandbox diagnostics.

/// The sandbox distribution name of this platform, if supported.
pub(crate) fn current_target() -> Option<&'static str> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => Some("win32-x64"),
        ("windows", "aarch64") => Some("win32-arm64"),
        ("macos", "x86_64") => Some("darwin-x64"),
        ("macos", "aarch64") => Some("darwin-arm64"),
        ("linux", "x86_64") => Some("linux-x64"),
        ("linux", "aarch64") => Some("linux-arm64"),
        ("linux", "loongarch64") => Some("linux-loongarch64"),
        ("linux", "riscv64") => Some("linux-riscv64"),
        _ => None,
    }
}
