//! Recognize explicit waits in literal shell commands submitted by the model.

use std::borrow::Cow;

use crate::runtime::{
    command_words::{command_starts, program_name, same_program, shell_script},
    tool_shell::ToolShellKind,
};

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
                segment
            };
            let Ok(words) = shell_words::split(command) else {
                continue;
            };
            let starts = command_starts(&words).collect::<Vec<_>>();
            if let Some([nested, ..]) = starts.iter().copied().find_map(shell_script) {
                scripts.push((Cow::Owned(nested.clone()), ToolShellKind::UnixBash));
                continue;
            }
            let Some(program) = starts.last().and_then(|start| start.first()) else {
                continue;
            };
            let program = program_name(program);
            if same_program(program, "sleep") {
                return Some("sleep");
            }
            if standalone && same_program(program, "wait") {
                return Some("wait");
            }
            if powershell && program.eq_ignore_ascii_case("Start-Sleep") {
                return Some("Start-Sleep");
            }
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
