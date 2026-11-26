//! TUI commands for the current local session's managed browser.

use tokio::{sync::mpsc, task::JoinHandle};
use vanora_core::{BrowserControl, BrowserStatus};
use vanora_protocol::browser::{Engine, LaunchOptions};

use crate::{App, UiEvent, clear_submitted_command};

const USAGE: &str = "Usage /browser start <chromium|firefox> [--headless] | status | stop";

#[derive(Default)]
pub(crate) struct BrowserUi {
    control: Option<BrowserControl>,
    task: Option<JoinHandle<()>>,
}

impl BrowserUi {
    pub(crate) fn local(control: BrowserControl) -> Self {
        Self {
            control: Some(control),
            task: None,
        }
    }
}

impl Drop for BrowserUi {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

enum Command {
    Status,
    Start(Engine, bool),
    Stop,
}

fn parse(input: &str) -> Option<Command> {
    let mut parts = input.split_whitespace();
    match parts.next() {
        None => Some(Command::Status),
        Some("status") if parts.next().is_none() => Some(Command::Status),
        Some("stop") if parts.next().is_none() => Some(Command::Stop),
        Some("start") => {
            let engine = match parts.next()? {
                "chromium" => Engine::Chromium,
                "firefox" => Engine::Firefox,
                _ => return None,
            };
            let headless = match parts.next() {
                None => false,
                Some("--headless") if parts.next().is_none() => true,
                _ => return None,
            };
            Some(Command::Start(engine, headless))
        }
        _ => None,
    }
}

pub(crate) fn command(
    app: &mut App,
    tab_id: usize,
    events: &mpsc::UnboundedSender<(usize, UiEvent)>,
    prompt: &str,
    arguments: &str,
) -> bool {
    clear_submitted_command(app, prompt);
    let Some(request) = parse(arguments) else {
        app.status = USAGE.to_owned();
        return true;
    };
    let Some(control) = app.browser.control.clone() else {
        app.status = "Browser control requires a local TUI session.".to_owned();
        return true;
    };

    if let Some(task) = &app.browser.task
        && !task.is_finished()
    {
        if matches!(request, Command::Stop) {
            task.abort();
        } else {
            app.status = "A browser command is in progress.".to_owned();
            return true;
        }
    }

    app.status = match request {
        Command::Start(engine, _) => format!("Starting {}…", engine.as_str()),
        Command::Status => "Checking browser status…".to_owned(),
        Command::Stop => "Stopping browser…".to_owned(),
    };
    let events = events.clone();
    app.browser.task = Some(tokio::spawn(async move {
        let message = match request {
            Command::Status => status_message(control.status().await),
            Command::Stop => match control.stop().await {
                Ok(()) => "Browser stopped.".to_owned(),
                Err(error) => format!("Browser · {error}"),
            },
            Command::Start(engine, headless) => {
                let variable = match engine {
                    Engine::Chromium => "VANORA_CHROMIUM",
                    Engine::Firefox => "VANORA_FIREFOX",
                };
                let options = LaunchOptions {
                    engine,
                    headless,
                    browser_path: std::env::var_os(variable).map(Into::into),
                    driver_path: (engine == Engine::Firefox)
                        .then(|| std::env::var_os("VANORA_GECKODRIVER").map(Into::into))
                        .flatten(),
                };
                match control.start(options).await {
                    Ok(status) => status_message(status),
                    Err(error) => format!("Browser · {error}"),
                }
            }
        };
        let _ = events.send((tab_id, UiEvent::BrowserCommandFinished(message)));
    }));
    true
}

fn status_message(status: BrowserStatus) -> String {
    if let Some(engine) = status.engine
        && status.running
    {
        let engine = engine.as_str();
        let version = status.version.as_deref().unwrap_or("unknown version");
        let mode = if status.headless {
            "headless"
        } else {
            "visible"
        };
        format!("Browser · {engine} {version} · {mode}")
    } else {
        "No managed browser running. Start one with /browser start.".to_owned()
    }
}
