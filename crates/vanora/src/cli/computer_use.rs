//! Computer Use helper entry point and host diagnostics.

use std::{
    env,
    ffi::OsString,
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Duration,
};

use crate::protocol::computer_use::{ErrorCode, Failure};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(
    name = "vanora computer-use",
    about = "Inspect the desktop available to Vanora"
)]
struct Args {
    /// X11 display for the status and helper commands.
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
    Helper {
        #[arg(long)]
        registered: bool,
        #[arg(long, requires = "registered")]
        allow_control: bool,
        #[arg(long, requires = "allow_control")]
        allow_clipboard_write: bool,
    },
    /// Listen for an explicitly registered runtime from this Windows graphical login.
    #[cfg(windows)]
    Listen {
        /// Name shared with the registered runtime configuration.
        #[arg(long)]
        name: String,
        /// Account or service SID authorized to connect.
        #[arg(long)]
        runtime_sid: String,
        /// Windows session ID of the registered runtime.
        #[arg(long, default_value_t = 0)]
        runtime_session: u32,
        /// Allow control on this dedicated test desktop.
        #[arg(long)]
        allow_control: bool,
        /// Allow this runtime to request clipboard writes.
        #[arg(long, requires = "allow_control")]
        allow_clipboard_write: bool,
    },
    /// Expose a configured test desktop to an MCP client on stdio.
    Mcp {
        /// Name of the configured test desktop.
        #[arg(long)]
        environment: String,
        /// Workspace matched against the desktop configuration. Defaults to the current directory.
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Allow the client to open a control grant for this test desktop.
        #[arg(long)]
        allow_control: bool,
        /// Let the client request clipboard write access for this test desktop.
        #[arg(long, requires = "allow_control")]
        allow_clipboard_write: bool,
    },
}

pub(super) fn run(arguments: impl Iterator<Item = OsString>) -> Result<ExitCode> {
    let Args { display, command } = Args::parse_from(arguments);
    match command {
        DesktopCommand::Status => {
            desktop_key(display.as_deref())?;
            let backend = crate::computer_use::connect(display.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&backend.status()?)?);
        }
        DesktopCommand::Helper {
            registered,
            allow_control,
            allow_clipboard_write,
        } => {
            let key = desktop_key(display.as_deref())?;
            let settings = crate::runtime::user_settings_path()?;
            let config = settings
                .parent()
                .context("resolve Vanora configuration directory")?;
            let mut desktop_lock = None;
            let connect = || {
                if desktop_lock.is_none() {
                    desktop_lock = Some(lock_desktop(config, &key)?);
                }
                crate::computer_use::connect(display.as_deref())
            };
            if registered {
                crate::computer_use::run_registered_helper(
                    connect,
                    allow_control,
                    allow_clipboard_write,
                )?;
            } else {
                crate::computer_use::run_helper(connect)?;
            }
        }
        #[cfg(windows)]
        DesktopCommand::Listen {
            name,
            runtime_sid,
            runtime_session,
            allow_control,
            allow_clipboard_write,
        } => {
            desktop_key(display.as_deref())?;
            let executable =
                env::current_exe().context("locate the installed Windows desktop helper")?;
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?
                .block_on(crate::computer_use::listen_registered_windows_helper(
                    &executable,
                    &name,
                    &runtime_sid,
                    runtime_session,
                    allow_control,
                    allow_clipboard_write,
                ))?;
        }
        DesktopCommand::Mcp {
            environment,
            workspace,
            allow_control,
            allow_clipboard_write,
        } => {
            if display.is_some() {
                bail!("The MCP desktop display comes from the test desktop configuration.");
            }
            let workspace = match workspace {
                Some(workspace) => workspace,
                None => env::current_dir().context("resolve the MCP workspace")?,
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            let result = runtime.block_on(crate::runtime::serve_computer_use_mcp_with_clipboard(
                &workspace,
                &environment,
                allow_control,
                allow_clipboard_write,
                tokio::io::BufReader::new(tokio::io::stdin()),
                tokio::io::stdout(),
            ));
            // A disconnected client can leave a blocking stdio worker behind.
            runtime.shutdown_timeout(Duration::from_secs(1));
            result?;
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

    /// Locks a desktop file, yielding until a concurrent fork has closed its inherited copy of
    /// the previous lock. The kernel releases an inherited `flock` only when every process that
    /// holds the descriptor exits, so a freshly forked test child can briefly keep it alive.
    fn lock_when_free(directory: &Path, key: &str) -> Result<File> {
        let mut last = None;
        for _ in 0..1024 {
            match lock_desktop(directory, key) {
                Ok(file) => return Ok(file),
                Err(error) => last = Some(error),
            }
            std::thread::yield_now();
        }
        Err(last.unwrap_or_else(|| anyhow::anyhow!("desktop lock did not become free")))
    }

    #[test]
    fn a_busy_desktop_can_be_reopened_after_the_holder_releases_it() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let holder = lock_when_free(directory.path(), "fixture")?;
        let error = lock_desktop(directory.path(), "fixture").unwrap_err();
        assert_eq!(
            error.downcast_ref::<Failure>().map(|failure| failure.code),
            Some(ErrorCode::DesktopBusy)
        );
        drop(holder);
        lock_when_free(directory.path(), "fixture")?;
        Ok(())
    }
}
