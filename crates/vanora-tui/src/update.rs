//! TUI `/update` command and non-blocking startup update check.

use std::path::PathBuf;

use tokio::sync::mpsc;
use vanora_core::runtime::self_update::{
    CheckOptions, SelfUpdateOptions, SelfUpdateStatus, UpdateNotice, cached_or_fetch_update_check,
    check_for_updates, is_update_check_enabled, perform_self_update, read_update_check_setting,
    set_update_check_enabled,
};

use super::*;
use crate::slash_commands::CommandContext;

/// Result delivered back to the active tab after a `/update` background operation completes.
#[derive(Clone, Debug)]
pub(crate) struct UpdateCommandResult {
    pub(crate) status: String,
    pub(crate) transcript_line: String,
    pub(crate) available_update: Option<UpdateNotice>,
    pub(crate) clear_available_update: bool,
}

/// Spawn a silent background check on TUI startup when `checkForUpdates` is enabled.
///
/// Uses the 24-hour cache in `<agent-dir>/cache/update-check.json` and swallows
/// offline or transient network errors so startup never blocks or warns.
pub(crate) fn spawn_startup_check(
    user_config_dir: PathBuf,
    tab_id: usize,
    event_tx: mpsc::UnboundedSender<(usize, UiEvent)>,
) {
    if !is_update_check_enabled(&user_config_dir) {
        return;
    }
    tokio::spawn(async move {
        if let Ok(outcome) = cached_or_fetch_update_check(&user_config_dir, false).await
            && let Some(notice) = outcome.into_notice()
        {
            let _ = event_tx.send((tab_id, UiEvent::UpdateAvailable(notice)));
        }
    });
}

#[derive(Debug, Eq, PartialEq)]
enum ParsedUpdateCommand {
    Check {
        prerelease: bool,
    },
    Install {
        prerelease: bool,
        version: Option<String>,
        force: bool,
    },
    AutoStatus,
    AutoSet(bool),
}

fn parse_arguments(raw: &str) -> std::result::Result<ParsedUpdateCommand, String> {
    let tokens = raw.split_whitespace().collect::<Vec<_>>();
    if tokens.is_empty() {
        return Ok(ParsedUpdateCommand::Install {
            prerelease: false,
            version: None,
            force: false,
        });
    }
    if tokens[0] == "auto" {
        return match tokens.get(1).copied() {
            None | Some("status") if tokens.len() <= 2 => Ok(ParsedUpdateCommand::AutoStatus),
            Some("on") if tokens.len() == 2 => Ok(ParsedUpdateCommand::AutoSet(true)),
            Some("off") if tokens.len() == 2 => Ok(ParsedUpdateCommand::AutoSet(false)),
            _ => Err("Usage: /update auto [on|off|status]".to_owned()),
        };
    }

    let mut check = false;
    let mut prerelease = false;
    let mut force = false;
    let mut version: Option<String> = None;

    for token in tokens {
        match token {
            "check" | "--check" => check = true,
            "--pre" | "--prerelease" => prerelease = true,
            "--force" => force = true,
            other if other.starts_with('-') => {
                return Err(format!(
                    "Unknown /update option `{other}`. Usage: /update [check | <version> | --pre | auto [on|off|status]]"
                ));
            }
            other => {
                if version.is_some() {
                    return Err(
                        "Usage: /update [check | <version> | --pre | auto [on|off|status]]"
                            .to_owned(),
                    );
                }
                version = Some(other.to_owned());
            }
        }
    }

    if check {
        if version.is_some() || force {
            return Err("`/update check` cannot be combined with a version or --force".to_owned());
        }
        return Ok(ParsedUpdateCommand::Check { prerelease });
    }
    Ok(ParsedUpdateCommand::Install {
        prerelease,
        version,
        force,
    })
}

pub(crate) fn handle_command(ctx: &mut CommandContext<'_>, prompt: &str, arguments: &str) -> bool {
    let tab = &mut ctx.tabs[ctx.active_tab];
    clear_submitted_command(&mut tab.app, prompt);
    if tab.app.self_update_pending {
        tab.app.report_diagnostic(
            "An update operation is already running",
            Duration::from_secs(3),
        );
        return true;
    }

    let parsed = match parse_arguments(arguments) {
        Ok(parsed) => parsed,
        Err(message) => {
            tab.app.status = message;
            return true;
        }
    };

    let config_dir = user_config_dir().ok();
    match parsed {
        ParsedUpdateCommand::AutoStatus => {
            let enabled = config_dir.as_deref().is_none_or(is_update_check_enabled);
            let stored = config_dir
                .as_deref()
                .and_then(|dir| read_update_check_setting(dir).ok().flatten());
            let state = if enabled { "on" } else { "off" };
            let detail = match stored {
                Some(false) if enabled => " (overridden by environment)",
                Some(true) | None if !enabled => " (disabled by environment)",
                _ => "",
            };
            tab.app.status = format!("Startup update check: {state}{detail}");
            tab.app.transcript.push_str(&format!(
                "\n[update] Startup update check: {state}{detail}\n"
            ));
            tab.app.follow_stream_output();
            true
        }
        ParsedUpdateCommand::AutoSet(enabled) => {
            let Some(dir) = config_dir.as_deref() else {
                tab.app
                    .report_command_error("Could not save update preference", "missing config dir");
                return true;
            };
            match set_update_check_enabled(dir, Some(enabled)) {
                Ok(()) => {
                    let state = if enabled { "on" } else { "off" };
                    if !enabled {
                        tab.app.available_update = None;
                    }
                    tab.app.status = format!("Startup update check: {state}");
                    tab.app
                        .transcript
                        .push_str(&format!("\n[update] Startup update check set to {state}\n"));
                    tab.app.follow_stream_output();
                }
                Err(error) => tab.app.report_command_error(
                    "Could not save update preference",
                    &format!("{error:#}"),
                ),
            }
            true
        }
        ParsedUpdateCommand::Check { prerelease } => {
            let tab_id = tab.id;
            let event_tx = ctx.event_tx.clone();
            tab.app.self_update_pending = true;
            tab.app.status = "Checking for Vanora updates…".to_owned();
            tokio::spawn(async move {
                let options = CheckOptions::from_env(config_dir, prerelease);
                let result = check_for_updates(&options)
                    .await
                    .map(|outcome| {
                        let notice = outcome.clone().into_notice();
                        if outcome.update_available
                            && let Some(latest) = outcome.latest_version.as_deref()
                        {
                            let mut line = format!(
                                "[update] Update available: v{} -> v{latest}",
                                outcome.current_version
                            );
                            if let Some(url) = outcome.release_url.as_deref() {
                                line.push_str(&format!(" ({url})"));
                            }
                            if outcome.asset_available {
                                line.push_str(" · run /update to install");
                            } else if let Some(asset) = outcome.asset_name.as_deref() {
                                line.push_str(&format!(
                                    " · asset `{asset}` not published yet"
                                ));
                            }
                            UpdateCommandResult {
                                status: format!("Update available · v{latest}"),
                                transcript_line: line,
                                available_update: notice,
                                clear_available_update: false,
                            }
                        } else if let Some(latest) = outcome.latest_version.as_deref() {
                            UpdateCommandResult {
                                status: format!("Vanora v{} is up to date", outcome.current_version),
                                transcript_line: format!(
                                    "[update] Vanora v{} is up to date (latest: v{latest})",
                                    outcome.current_version
                                ),
                                available_update: None,
                                clear_available_update: true,
                            }
                        } else {
                            UpdateCommandResult {
                                status: format!("Vanora v{} is up to date", outcome.current_version),
                                transcript_line: format!(
                                    "[update] Vanora v{} is up to date (no published releases found on this channel)",
                                    outcome.current_version
                                ),
                                available_update: None,
                                clear_available_update: true,
                            }
                        }
                    })
                    .map_err(|error| format!("{error:#}"));
                let _ = event_tx.send((tab_id, UiEvent::UpdateCommandFinished { result }));
            });
            true
        }
        ParsedUpdateCommand::Install {
            prerelease,
            version,
            force,
        } => {
            let tab_id = tab.id;
            let event_tx = ctx.event_tx.clone();
            let remote_host = tab.host.clone();
            tab.app.self_update_pending = true;
            tab.app.status = "Updating Vanora…".to_owned();
            tokio::spawn(async move {
                // Interactive `sudo` prompts cannot run safely under raw alternate-screen TUI mode,
                // so macOS `.app` bundle installs stage the verified `.pkg` and print the command.
                let options =
                    SelfUpdateOptions::from_env(config_dir, prerelease, version, force, false);
                let result = perform_self_update(&options)
                    .await
                    .map(|outcome| match outcome.status {
                        SelfUpdateStatus::UpToDate => UpdateCommandResult {
                            status: format!("Vanora v{} is already up to date", outcome.current_version),
                            transcript_line: format!(
                                "[update] Vanora v{} is already up to date",
                                outcome.current_version
                            ),
                            available_update: None,
                            clear_available_update: true,
                        },
                        SelfUpdateStatus::Updated => {
                            let scope_note = if remote_host.is_some() {
                                " Restart this TUI to use the new local client (remote hosts update separately)."
                            } else {
                                " Restart Vanora (and run `vanora daemon restart` if using a shared daemon) to switch to the new build."
                            };
                            UpdateCommandResult {
                                status: format!(
                                    "Updated to v{} · restart Vanora",
                                    outcome.target_version
                                ),
                                transcript_line: format!(
                                    "[update] Updated Vanora v{} -> v{} ({}).{scope_note}",
                                    outcome.current_version,
                                    outcome.target_version,
                                    outcome.executable_path.display()
                                ),
                                available_update: None,
                                clear_available_update: true,
                            }
                        }
                        SelfUpdateStatus::StagedPkg => {
                            let cmd = outcome
                                .install_command
                                .as_deref()
                                .unwrap_or("sudo /usr/sbin/installer -pkg <path> -target /");
                            UpdateCommandResult {
                                status: format!(
                                    "Verified v{} installer · run in shell",
                                    outcome.target_version
                                ),
                                transcript_line: format!(
                                    "[update] Verified macOS installer for v{}. Run: {cmd}",
                                    outcome.target_version
                                ),
                                available_update: None,
                                clear_available_update: false,
                            }
                        }
                    })
                    .map_err(|error| format!("{error:#}"));
                let _ = event_tx.send((tab_id, UiEvent::UpdateCommandFinished { result }));
            });
            true
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_update_slash_arguments() {
        assert_eq!(
            parse_arguments(""),
            Ok(ParsedUpdateCommand::Install {
                prerelease: false,
                version: None,
                force: false,
            })
        );
        assert_eq!(
            parse_arguments("check --pre"),
            Ok(ParsedUpdateCommand::Check { prerelease: true })
        );
        assert_eq!(
            parse_arguments("v0.1.0-rc.2 --force"),
            Ok(ParsedUpdateCommand::Install {
                prerelease: false,
                version: Some("v0.1.0-rc.2".to_owned()),
                force: true,
            })
        );
        assert_eq!(parse_arguments("auto"), Ok(ParsedUpdateCommand::AutoStatus));
        assert_eq!(
            parse_arguments("auto off"),
            Ok(ParsedUpdateCommand::AutoSet(false))
        );
        assert_eq!(
            parse_arguments("auto on"),
            Ok(ParsedUpdateCommand::AutoSet(true))
        );
        assert!(parse_arguments("check v0.1.0").is_err());
        assert!(parse_arguments("--bogus").is_err());
    }

    #[test]
    fn worker_events_update_notice_and_report_update_outcomes() {
        let mut app = App::new("openai", None, "gpt-4o", String::new(), None);
        app.quiet_startup = true;
        let notice = UpdateNotice {
            current_version: "0.1.0-rc.1".to_owned(),
            latest_version: "0.1.0-rc.2".to_owned(),
            latest_tag: "v0.1.0-rc.2".to_owned(),
            release_url: "https://github.com/VANORA-Team/vanora/releases/tag/v0.1.0-rc.2"
                .to_owned(),
            prerelease: true,
        };
        app.handle_worker_event(UiEvent::UpdateAvailable(notice.clone()));
        assert_eq!(app.available_update, Some(notice));
        assert!(app.status.contains("v0.1.0-rc.2"), "{}", app.status);

        app.self_update_pending = true;
        app.handle_worker_event(UiEvent::UpdateCommandFinished {
            result: Ok(UpdateCommandResult {
                status: "Updated to v0.1.0-rc.2 · restart Vanora".to_owned(),
                transcript_line: "[update] Updated Vanora v0.1.0-rc.1 -> v0.1.0-rc.2".to_owned(),
                available_update: None,
                clear_available_update: true,
            }),
        });
        assert!(!app.self_update_pending);
        assert!(app.available_update.is_none());
        assert!(app.transcript.text.contains("v0.1.0-rc.2"));

        app.self_update_pending = true;
        app.handle_worker_event(UiEvent::UpdateCommandFinished {
            result: Err("SHA-256 mismatch".to_owned()),
        });
        assert!(!app.self_update_pending);
        assert_eq!(app.status, "Could not update Vanora");
    }
}
