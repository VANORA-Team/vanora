//! ACP terminal authentication using the normal Vanora credential store.

use std::{
    io::{self, IsTerminal, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use crate::runtime::{
    CancellationToken, LoginInteraction, LoginNotice, LoginOptions, LoginPrompt, LoginPromptOption,
    login_providers, perform_login,
};
use anyhow::{Context, Result, bail, ensure};
use crossterm::{
    event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    terminal,
};

// The reader of the terminal interface delivers a character typed with AltGr
// as text on Windows. A build without that interface has to read it plainly.
#[cfg(feature = "tui")]
use crate::tui::read_event;
#[cfg(not(feature = "tui"))]
use crossterm::event::read as read_event;

pub(super) async fn login(provider: Option<&str>) -> Result<()> {
    ensure!(
        io::stdin().is_terminal() && io::stderr().is_terminal(),
        "Vanora sign-in requires an interactive terminal"
    );
    let provider = provider
        .map(str::to_owned)
        .or_else(|| std::env::var("VANORA_PROVIDER").ok());
    let choices = login_providers(None)?
        .into_iter()
        .filter(|method| {
            provider
                .as_ref()
                .is_none_or(|id| id.eq_ignore_ascii_case(&method.id))
        })
        .collect::<Vec<_>>();
    ensure!(
        !choices.is_empty(),
        "no interactive sign-in method is available for this provider"
    );
    let selected = if choices.len() == 1 {
        0
    } else {
        let options = choices
            .iter()
            .enumerate()
            .map(|(index, method)| LoginPromptOption {
                id: index.to_string(),
                label: format!(
                    "{} · {}",
                    method.name,
                    method
                        .login_label
                        .as_deref()
                        .unwrap_or(method.auth_type.as_str())
                ),
                description: None,
            })
            .collect();
        terminal_prompt(LoginPrompt::Select {
            message: "Choose a Vanora sign-in method".into(),
            options,
        })
        .await?
        .parse()
        .context("invalid sign-in method")?
    };
    let method = choices.get(selected).context("unknown sign-in method")?;
    let cancel = CancellationToken::new();
    let interaction = LoginInteraction::new(cancel.clone(), terminal_prompt, display_notice);
    let options = LoginOptions::default();
    let login = perform_login(&method.id, method.auth_type, &interaction, &options);
    tokio::pin!(login);
    let completed = tokio::select! {
        result = &mut login => result,
        signal = tokio::signal::ctrl_c() => {
            signal.context("watch for sign-in cancellation")?;
            cancel.cancel();
            login.await
        }
    }?;
    eprintln!("Signed in to {}.", completed.provider_name);
    Ok(())
}

async fn terminal_prompt(prompt: LoginPrompt) -> Result<String> {
    struct Abandon(Arc<AtomicBool>);
    impl Drop for Abandon {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let abandon = Abandon(Arc::new(AtomicBool::new(false)));
    let flag = Arc::clone(&abandon.0);
    tokio::task::spawn_blocking(move || read_prompt(prompt, &flag)).await?
}

fn read_prompt(prompt: LoginPrompt, abandoned: &AtomicBool) -> Result<String> {
    struct RawMode;
    impl Drop for RawMode {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
        }
    }
    let options = match &prompt {
        LoginPrompt::Select { options, .. } => options.as_slice(),
        _ => &[],
    };
    let masked = matches!(
        prompt,
        LoginPrompt::Secret { .. } | LoginPrompt::ManualCode { .. }
    );
    eprintln!("{}", prompt.message());
    for (index, option) in options.iter().enumerate() {
        eprintln!("  {}. {}", index + 1, option.label);
    }
    terminal::enable_raw_mode()?;
    let _raw = RawMode;
    let mut stderr = io::stderr();
    let mut value = String::new();
    loop {
        if abandoned.load(Ordering::Relaxed) {
            writeln!(stderr, "\r")?;
            bail!("sign-in prompt closed");
        }
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        match read_event()? {
            Event::Paste(text) => {
                for character in text.chars().filter(|character| !character.is_control()) {
                    value.push(character);
                    write!(stderr, "{}", if masked { '*' } else { character })?;
                }
            }
            Event::Key(key) if key.kind != KeyEventKind::Release => match key.code {
                KeyCode::Esc => bail!("sign-in cancelled"),
                KeyCode::Char('c' | 'd') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    write!(stderr, "\r\n")?;
                    bail!("sign-in cancelled");
                }
                KeyCode::Enter => {
                    write!(stderr, "\r\n")?;
                    if options.is_empty() {
                        return Ok(value);
                    }
                    if let Some(option) = value
                        .trim()
                        .parse::<usize>()
                        .ok()
                        .and_then(|number| number.checked_sub(1))
                        .and_then(|index| options.get(index))
                    {
                        return Ok(option.id.clone());
                    }
                    write!(stderr, "Enter a number from 1 to {}: ", options.len())?;
                    value.clear();
                }
                KeyCode::Backspace if value.pop().is_some() => write!(stderr, "\x08 \x08")?,
                KeyCode::Char(character)
                    if !character.is_control()
                        && !key
                            .modifiers
                            .intersects(KeyModifiers::ALT | KeyModifiers::CONTROL) =>
                {
                    value.push(character);
                    write!(stderr, "{}", if masked { '*' } else { character })?;
                }
                _ => {}
            },
            _ => {}
        }
        stderr.flush()?;
    }
}

fn display_notice(notice: LoginNotice) {
    match notice {
        LoginNotice::Info { message, links } => {
            eprintln!("{message}");
            for link in links {
                eprintln!("{}", link.url);
            }
        }
        LoginNotice::AuthUrl { url, instructions } => {
            if let Some(instructions) = instructions {
                eprintln!("{instructions}");
            }
            eprintln!("Open {url}");
        }
        LoginNotice::DeviceCode {
            user_code,
            verification_uri,
            ..
        } => {
            eprintln!("Open {verification_uri} and enter {user_code}");
        }
        LoginNotice::Progress(message) => eprintln!("{message}"),
        LoginNotice::ClearPrompt => {}
    }
}
