//! Recognize explicit waits in literal shell commands submitted by the model.

use std::borrow::Cow;

use crate::runtime::tool_shell::ToolShellKind;

pub(super) fn explicit_wait(command: &str, shell: ToolShellKind) -> Option<&'static str> {
    let mut scripts = vec![(Cow::Borrowed(command), shell)];
    while let Some((script, shell)) = scripts.pop() {
        let powershell = shell == ToolShellKind::WindowsPowerShell;
        let segments = command_segments(&script, powershell);
        let standalone = segments.len() == 1;
        for segment in segments {
            let command = if powershell {
                match segment.strip_prefix('&') {
                    Some(invocation) => invocation.trim_start(),
                    None if segment.starts_with(['\'', '"']) => continue,
                    None => segment,
                }
            } else {
                // These unquoted shell keywords can precede a simple command.
                let mut command = segment;
                while let Some((word, rest)) = command.split_once(char::is_whitespace) {
                    if !matches!(
                        word,
                        "if" | "then" | "elif" | "else" | "while" | "until" | "do" | "!" | "{"
                    ) {
                        break;
                    }
                    command = rest.trim_start();
                }
                command
            };
            let Ok(words) = shell_words::split(command) else {
                continue;
            };
            let Some((program, args)) = command_words(&words) else {
                continue;
            };
            let name = if shell == ToolShellKind::UnixBash {
                Cow::Borrowed(program.rsplit('/').next().unwrap_or(program))
            } else {
                Cow::Owned(
                    program
                        .rsplit(['/', '\\'])
                        .next()
                        .unwrap_or(program)
                        .to_ascii_lowercase(),
                )
            };
            let executable = if shell == ToolShellKind::UnixBash {
                name.as_ref()
            } else {
                name.strip_suffix(".exe").unwrap_or(&name)
            };
            match executable {
                "sleep" => return Some("sleep"),
                "wait" if standalone => return Some("wait"),
                "start-sleep" if powershell => return Some("Start-Sleep"),
                "bash" | "sh" | "dash" | "zsh" => {
                    let script_argument = args
                        .iter()
                        .take_while(|arg| arg.starts_with('-') && arg.as_str() != "--")
                        .position(|arg| !arg.starts_with("--") && arg[1..].contains('c'));
                    if let Some(script) = script_argument.and_then(|index| args.get(index + 1)) {
                        scripts.push((Cow::Owned(script.clone()), ToolShellKind::UnixBash));
                    }
                }
                _ => {}
            }
        }
    }
    None
}

fn command_words(mut words: &[String]) -> Option<(&str, &[String])> {
    while let Some((program, args)) = words.split_first() {
        let assignment = program.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        });
        if assignment || matches!(program.as_str(), "env" | "command" | "builtin" | "exec") {
            words = match args {
                [option, rest @ ..] if option == "--" => rest,
                _ => args,
            };
        } else {
            return Some((program, args));
        }
    }
    None
}

fn command_segments(script: &str, powershell: bool) -> Vec<&str> {
    let mut segments = Vec::new();
    let mut start = 0;
    let mut quote = None;
    let mut chars = script.char_indices().peekable();
    while let Some((index, character)) = chars.next() {
        if character == if powershell { '`' } else { '\\' } && quote != Some('\'') {
            chars.next();
        } else if let Some(delimiter) = quote {
            if character == delimiter {
                quote = None;
            }
        } else if matches!(character, '\'' | '"') {
            quote = Some(character);
        } else if character == '#'
            && (index == start || script[..index].ends_with(char::is_whitespace))
        {
            segments.push(&script[start..index]);
            let Some((end, _)) = chars.find(|(_, character)| *character == '\n') else {
                start = script.len();
                break;
            };
            start = end + 1;
        } else if powershell
            && character == '<'
            && chars.peek().is_some_and(|(_, next)| *next == '#')
        {
            // A PowerShell block comment can span several apparent commands.
            let Some(end) = script[index + 2..].find("#>") else {
                break;
            };
            let end = index + 2 + end + 2;
            while chars.peek().is_some_and(|(index, _)| *index < end) {
                chars.next();
            }
        } else if powershell
            && character == '@'
            && chars
                .peek()
                .is_some_and(|(_, next)| matches!(next, '\'' | '"'))
        {
            segments.push(&script[start..index]);
            start = script.len();
            break;
        } else if !powershell
            && (character == '`'
                || character == '<' && chars.peek().is_some_and(|(_, next)| *next == '<')
                || character == '$' && chars.peek().is_some_and(|(_, next)| *next == '('))
        {
            // Shell substitutions and here-documents can contain separators in data.
            // Leave that portion to the shell instead of guessing which words execute.
            if script[..index].ends_with(char::is_whitespace) {
                segments.push(&script[start..index]);
            }
            start = script.len();
            break;
        } else if matches!(character, ';' | '|' | '\n') || !powershell && character == '&' {
            segments.push(&script[start..index]);
            start = index + 1;
        }
    }
    segments.push(&script[start..]);
    segments
        .into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}
