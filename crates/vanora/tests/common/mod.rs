use std::{path::Path, process::Command};

pub fn isolated_vanora(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_vanora"));
    command
        .env_clear()
        .env("HOME", home)
        .env("USERPROFILE", home);
    // Winsock uses SystemRoot to locate its provider DLLs.
    #[cfg(windows)]
    command.env(
        "SystemRoot",
        std::env::var_os("SystemRoot").expect("Windows SystemRoot"),
    );
    command
}
