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

/// The certificate in the identity file of a shared Core, without its key.
pub fn core_certificate(identity: &Path) -> anyhow::Result<String> {
    use anyhow::Context;

    let pem = std::fs::read_to_string(identity)?;
    let begin = pem
        .find("-----BEGIN CERTIFICATE-----")
        .context("the Core has no certificate")?;
    let end = pem
        .find("-----END CERTIFICATE-----")
        .context("the Core's certificate is cut short")?
        + "-----END CERTIFICATE-----".len();
    Ok(pem[begin..end].to_owned())
}
