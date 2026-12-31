//! CLI front end for `vanora update` (update checks, self-update, and model catalog refresh).

use std::{
    ffi::OsString,
    io::{self, IsTerminal},
    path::Path,
    process::{Command, ExitCode},
};

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use serde::Serialize;

use crate::runtime::{
    daemon::daemon_file_path,
    self_update::{
        CheckOptions, SelfUpdateOptions, SelfUpdateOutcome, SelfUpdateStatus, UpdateCheckOutcome,
        check_for_updates, perform_self_update,
    },
};

use super::{daemon::live_daemon_endpoint, remote_control::local_daemon_client, write_json_line};

#[derive(Debug, Parser)]
#[command(
    name = "vanora update",
    disable_version_flag = true,
    about = "Check for Vanora updates, self-update the binary, or refresh model catalogs",
    after_help = "Examples:\n  vanora update --check\n  vanora update\n  vanora update --pre\n  vanora update --version v0.1.0-rc.2\n  vanora update --models"
)]
struct UpdateArgs {
    #[command(subcommand)]
    command: Option<UpdateSubcommand>,

    /// Check whether a newer Vanora release is available without installing it.
    #[arg(long)]
    check: bool,

    /// Install a specific release version or tag (for example `0.1.0-rc.2` or `v0.1.0-rc.2`).
    #[arg(long = "version", value_name = "VERSION")]
    target_version: Option<String>,

    /// Include pre-release builds even when currently running a stable release.
    #[arg(long = "pre", alias = "prerelease")]
    prerelease: bool,

    /// Reinstall even when already running the target release.
    #[arg(long)]
    force: bool,

    /// Refresh remote provider model catalogs instead of updating the Vanora binary.
    #[arg(long)]
    models: bool,

    /// Emit machine-readable JSON on stdout.
    #[arg(long)]
    json: bool,
}

#[derive(Debug, Subcommand)]
enum UpdateSubcommand {
    /// Check whether a newer Vanora release is available without installing it.
    Check {
        /// Include pre-release builds even when currently running a stable release.
        #[arg(long = "pre", alias = "prerelease")]
        prerelease: bool,
        /// Emit machine-readable JSON on stdout.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum DaemonUpdateAction {
    NotRunning,
    Restarted,
    DeferredActiveTasks { active_tasks: usize },
    RestartFailed { error: String },
}

pub(super) async fn run(argv: impl IntoIterator<Item = OsString>) -> Result<ExitCode> {
    let args = UpdateArgs::parse_from(argv);
    let json_output = args.json
        || matches!(
            args.command,
            Some(UpdateSubcommand::Check { json: true, .. })
        );
    match run_inner(args).await {
        Ok(code) => Ok(code),
        Err(error) if json_output => {
            let message = format!("{error:#}");
            let mut out = io::stdout().lock();
            write_json_line(
                &mut out,
                &serde_json::json!({
                    "ok": false,
                    "error": message,
                }),
            )?;
            Ok(ExitCode::FAILURE)
        }
        Err(error) => Err(error),
    }
}

async fn run_inner(args: UpdateArgs) -> Result<ExitCode> {
    if args.models {
        ensure!(
            args.command.is_none()
                && !args.check
                && args.target_version.is_none()
                && !args.prerelease
                && !args.force,
            "--models cannot be combined with binary update flags"
        );
        crate::runtime::storage::migration::migrate_if_needed(&super::user_config_dir()?)?;
        super::update_model_catalogs().await?;
        if args.json {
            let mut out = io::stdout().lock();
            write_json_line(
                &mut out,
                &serde_json::json!({
                    "ok": true,
                    "models": true,
                }),
            )?;
        }
        return Ok(ExitCode::SUCCESS);
    }

    let (check_only, prerelease, json) = match args.command {
        Some(UpdateSubcommand::Check {
            prerelease: sub_pre,
            json: sub_json,
        }) => {
            ensure!(
                args.target_version.is_none() && !args.force,
                "`vanora update check` cannot be combined with --version or --force"
            );
            (true, args.prerelease || sub_pre, args.json || sub_json)
        }
        None => (args.check, args.prerelease, args.json),
    };

    let config_dir = super::user_config_dir().ok();

    if check_only {
        ensure!(!args.force, "--check cannot be combined with --force");
        let mut options = CheckOptions::from_env(config_dir, prerelease);
        options.requested_version = args.target_version;
        let outcome = check_for_updates(&options).await?;
        print_check_outcome(&outcome, json)?;
        return Ok(ExitCode::SUCCESS);
    }

    let interactive = io::stdin().is_terminal() && io::stderr().is_terminal();
    let options = SelfUpdateOptions::from_env(
        config_dir,
        prerelease,
        args.target_version,
        args.force,
        interactive && !json,
    );
    let outcome = perform_self_update(&options).await?;
    let daemon = if outcome.status == SelfUpdateStatus::Updated {
        handle_local_daemon_after_update(&outcome.executable_path).await
    } else {
        DaemonUpdateAction::NotRunning
    };
    print_update_outcome(&outcome, &daemon, json)?;
    Ok(ExitCode::SUCCESS)
}

async fn handle_local_daemon_after_update(installed_exe: &Path) -> DaemonUpdateAction {
    let Ok(path) = daemon_file_path() else {
        return DaemonUpdateAction::NotRunning;
    };
    let Ok(Some(endpoint)) = live_daemon_endpoint(&path) else {
        return DaemonUpdateAction::NotRunning;
    };
    let client = match local_daemon_client(&path, &endpoint) {
        Ok(Some(client)) => client,
        Ok(None) => {
            return DaemonUpdateAction::DeferredActiveTasks { active_tasks: 0 };
        }
        Err(error) => {
            return DaemonUpdateAction::RestartFailed {
                error: format!("connect to running daemon: {error:#}"),
            };
        }
    };
    match client.active_work_count().await {
        Ok(0) => {
            // Invoke the newly installed executable path rather than running
            // `daemon restart` in-process, because `/proc/self/exe` on Linux
            // points to `(deleted)` after an atomic rename.
            match tokio::task::spawn_blocking({
                let exe = installed_exe.to_path_buf();
                move || {
                    Command::new(&exe)
                        .args(["daemon", "restart"])
                        .output()
                        .with_context(|| format!("run `{} daemon restart`", exe.display()))
                }
            })
            .await
            {
                Ok(Ok(output)) if output.status.success() => DaemonUpdateAction::Restarted,
                Ok(Ok(output)) => {
                    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
                    DaemonUpdateAction::RestartFailed {
                        error: if stderr.is_empty() {
                            format!("`vanora daemon restart` exited with {}", output.status)
                        } else {
                            stderr
                        },
                    }
                }
                Ok(Err(error)) => DaemonUpdateAction::RestartFailed {
                    error: format!("{error:#}"),
                },
                Err(error) => DaemonUpdateAction::RestartFailed {
                    error: format!("join daemon restart task: {error}"),
                },
            }
        }
        Ok(active_tasks) => DaemonUpdateAction::DeferredActiveTasks { active_tasks },
        Err(error) => DaemonUpdateAction::RestartFailed {
            error: format!("check running daemon activity: {error:#}"),
        },
    }
}

fn print_check_outcome(outcome: &UpdateCheckOutcome, json: bool) -> Result<()> {
    if json {
        let mut out = io::stdout().lock();
        write_json_line(
            &mut out,
            &serde_json::json!({
                "ok": true,
                "currentVersion": outcome.current_version,
                "includePrerelease": outcome.include_prerelease,
                "latestVersion": outcome.latest_version,
                "latestTag": outcome.latest_tag,
                "releaseUrl": outcome.release_url,
                "prerelease": outcome.prerelease,
                "updateAvailable": outcome.update_available,
                "assetName": outcome.asset_name,
                "assetAvailable": outcome.asset_available,
                "fromCache": outcome.from_cache,
            }),
        )?;
        return Ok(());
    }

    match (&outcome.latest_version, &outcome.release_url) {
        (Some(latest), Some(url)) if outcome.update_available => {
            println!(
                "Update available: v{} -> v{latest}",
                outcome.current_version
            );
            println!("Release: {url}");
            if let Some(asset) = &outcome.asset_name
                && !outcome.asset_available
            {
                println!("Note: release asset `{asset}` or `SHA256SUMS` is not published yet.");
            } else {
                println!("Run `vanora update` to install.");
            }
        }
        (Some(latest), _) => {
            println!(
                "Vanora v{} is up to date (latest: v{latest}).",
                outcome.current_version
            );
        }
        (None, _) => {
            println!(
                "Vanora v{} is up to date (no published releases found on this channel).",
                outcome.current_version
            );
        }
    }
    Ok(())
}

fn print_update_outcome(
    outcome: &SelfUpdateOutcome,
    daemon: &DaemonUpdateAction,
    json: bool,
) -> Result<()> {
    if json {
        let mut out = io::stdout().lock();
        write_json_line(
            &mut out,
            &serde_json::json!({
                "ok": true,
                "status": outcome.status,
                "currentVersion": outcome.current_version,
                "targetVersion": outcome.target_version,
                "targetTag": outcome.target_tag,
                "releaseUrl": outcome.release_url,
                "assetName": outcome.asset_name,
                "sha256": outcome.sha256,
                "executablePath": outcome.executable_path,
                "stagedPkgPath": outcome.staged_pkg_path,
                "installCommand": outcome.install_command,
                "daemon": daemon,
            }),
        )?;
        return Ok(());
    }

    match outcome.status {
        SelfUpdateStatus::UpToDate => {
            println!("Vanora v{} is already up to date.", outcome.current_version);
        }
        SelfUpdateStatus::Updated => {
            println!(
                "Updated Vanora v{} -> v{} ({}).",
                outcome.current_version,
                outcome.target_version,
                outcome.executable_path.display()
            );
            match daemon {
                DaemonUpdateAction::NotRunning => {}
                DaemonUpdateAction::Restarted => {
                    println!(
                        "Restarted the local Vanora daemon on v{}.",
                        outcome.target_version
                    );
                }
                DaemonUpdateAction::DeferredActiveTasks { active_tasks } if *active_tasks > 0 => {
                    println!(
                        "The local Vanora daemon has {active_tasks} active task(s); run `vanora daemon restart` after they finish."
                    );
                }
                DaemonUpdateAction::DeferredActiveTasks { .. } => {
                    println!(
                        "The local Vanora daemon is still running; run `vanora daemon restart` to switch to v{}.",
                        outcome.target_version
                    );
                }
                DaemonUpdateAction::RestartFailed { error } => {
                    eprintln!(
                        "Could not restart the local Vanora daemon automatically ({error}); run `vanora daemon restart` manually."
                    );
                }
            }
        }
        SelfUpdateStatus::StagedPkg => {
            println!(
                "Downloaded and verified Vanora v{} installer ({}).",
                outcome.target_version,
                outcome
                    .staged_pkg_path
                    .as_ref()
                    .map_or_else(|| outcome.asset_name.clone(), |p| p.display().to_string())
            );
            if let Some(cmd) = &outcome.install_command {
                println!("Install it with: {cmd}");
            }
        }
    }
    Ok(())
}
