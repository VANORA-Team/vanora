//! Desktop helper entry point and host diagnostics.

use std::{
    env,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    path::Path,
    process::ExitCode,
};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use vanora_protocol::computer_use::{ErrorCode, Failure};

#[derive(Parser)]
#[command(
    name = "vanora computer-use",
    about = "Inspect the desktop available to Vanora"
)]
struct Args {
    #[arg(long, global = true, value_name = "DISPLAY")]
    display: Option<String>,
    #[command(subcommand)]
    command: DesktopCommand,
}

#[derive(Subcommand)]
enum DesktopCommand {
    /// Report capture and input capabilities in the current graphical session.
    Status,
    /// Serve Vanora's desktop protocol on private inherited pipes.
    #[command(hide = true)]
    Helper,
}

pub(super) fn run(arguments: impl Iterator<Item = OsString>) -> Result<ExitCode> {
    let Args { display, command } = Args::parse_from(arguments);
    let key = desktop_key(display.as_deref())?;
    match command {
        DesktopCommand::Status => {
            let backend = vanora_computer_use::connect(display.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&backend.capabilities())?);
        }
        DesktopCommand::Helper => {
            let settings = vanora_core::user_settings_path()?;
            let config = settings
                .parent()
                .context("resolve Vanora configuration directory")?;
            let mut desktop_lock = None;
            vanora_computer_use::run_helper(|| {
                if desktop_lock.is_none() {
                    desktop_lock = Some(lock_desktop(config, &key)?);
                }
                vanora_computer_use::connect(display.as_deref())
            })?;
        }
    }
    Ok(ExitCode::SUCCESS)
}

fn lock_desktop(directory: &Path, key: &str) -> Result<File> {
    let directory = directory.join("desktop-locks");
    fs::create_dir_all(&directory).context("create desktop lock directory")?;
    let path = directory.join(format!("{key}.lock"));
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .context("open desktop lock")?;
    if let Err(error) = fs2::FileExt::try_lock_exclusive(&file) {
        if error.raw_os_error() == fs2::lock_contended_error().raw_os_error() {
            return Err(
                Failure::new(ErrorCode::DesktopBusy, "Another helper owns this desktop.").into(),
            );
        }
        return Err(error).context("lock desktop");
    }
    Ok(file)
}

fn desktop_key(display: Option<&str>) -> Result<String> {
    if cfg!(target_os = "linux") {
        let inherited = env::var("DISPLAY").ok();
        if display.is_none()
            && (env::var_os("WAYLAND_DISPLAY").is_some()
                || env::var_os("XDG_SESSION_TYPE").is_some_and(|session| session == "wayland"))
        {
            return Ok("graphical-login".to_owned());
        }
        if let Some(display) = display.or(inherited.as_deref()) {
            let Some(local) = display
                .strip_prefix(':')
                .or_else(|| display.strip_prefix("unix/:"))
            else {
                bail!("desktop helper requires a local X11 display");
            };
            let display = local
                .split('.')
                .next()
                .unwrap_or_default()
                .parse::<u32>()
                .context("invalid local X11 display number")?;
            return Ok(format!("x11-{display}"));
        }
    } else if display.is_some() {
        bail!("--display is only available on Linux");
    }
    Ok("graphical-login".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_busy_desktop_can_be_reopened_after_the_holder_releases_it() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let holder = lock_desktop(directory.path(), "fixture")?;
        let error = lock_desktop(directory.path(), "fixture").unwrap_err();
        assert_eq!(
            error.downcast_ref::<Failure>().map(|failure| failure.code),
            Some(ErrorCode::DesktopBusy)
        );
        drop(holder);
        lock_desktop(directory.path(), "fixture")?;
        Ok(())
    }
}
