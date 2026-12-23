//! Which program a shell command runs.
//!
//! The first word of a command is often not its program. Shell keywords,
//! variable assignments, and launchers such as `sudo` or `xargs` can come
//! first. Permission rules, automatic review, and the refusal of explicit
//! waits all judge a command by its program, so they look behind these words
//! in one place.
//!
//! This recognizes how commands are ordinarily written. A command can still
//! hide its program, for example in a variable, so nothing here may be used to
//! prove that a command is harmless.

use std::borrow::Cow;

/// A program that runs the command it finds in its arguments.
struct Launcher {
    name: &'static str,
    /// Short options that take a value, which can be the next word.
    short: &'static str,
    /// Long options that take a value, which can be the next word.
    long: &'static [&'static str],
    /// Arguments of its own that stand between the options and the command.
    arguments: usize,
}

const fn launcher(
    name: &'static str,
    short: &'static str,
    long: &'static [&'static str],
    arguments: usize,
) -> Launcher {
    Launcher {
        name,
        short,
        long,
        arguments,
    }
}

const LAUNCHERS: &[Launcher] = &[
    launcher("builtin", "", &[], 0),
    launcher("busybox", "", &[], 0),
    launcher("caffeinate", "tw", &[], 0),
    launcher("command", "", &[], 0),
    launcher("coproc", "", &[], 0),
    launcher("doas", "Cau", &[], 0),
    // The value of `-S` is a command itself, so it is not skipped.
    launcher("env", "CPau", &["argv0", "chdir", "unset"], 0),
    launcher("eval", "", &[], 0),
    launcher("exec", "a", &[], 0),
    launcher("gtimeout", "ks", &["kill-after", "signal"], 1),
    launcher("ionice", "Pcnpu", &["class", "classdata"], 0),
    launcher("nice", "n", &["adjustment"], 0),
    launcher("nohup", "", &[], 0),
    launcher("setsid", "", &[], 0),
    launcher("stdbuf", "eio", &["error", "input", "output"], 0),
    launcher(
        "sudo",
        "CDRTUghprtu",
        &[
            "chdir",
            "chroot",
            "close-from",
            "command-timeout",
            "group",
            "host",
            "other-user",
            "prompt",
            "role",
            "type",
            "user",
        ],
        0,
    ),
    launcher("time", "fo", &["format", "output"], 0),
    launcher("timeout", "ks", &["kill-after", "signal"], 1),
    launcher(
        "xargs",
        "EIJLPRSadns",
        &[
            "arg-file",
            "delimiter",
            "max-args",
            "max-chars",
            "max-procs",
            "process-slot-var",
        ],
        0,
    ),
];

const FIND_ACTIONS: &[&str] = &["-exec", "-execdir", "-ok", "-okdir"];

/// Programs that run what follows one of these options, wherever it stands.
const COMMAND_OPTIONS: &[(&str, &[&str])] = &[
    ("cmd", &["/c", "/k"]),
    ("find", FIND_ACTIONS),
    ("powershell", &["-c", "-command"]),
    ("pwsh", &["-c", "-command"]),
];

impl Launcher {
    /// Whether the value of `option` is the next word.
    fn value_follows(&self, option: &str) -> bool {
        if let Some(long) = option.strip_prefix("--") {
            // `--user=ci` carries its value.
            return self.long.contains(&long);
        }
        // The first letter that takes a value also takes the rest of its word:
        // `-uci` is complete, and in `-nu ci` the value follows.
        option
            .find(|letter: char| self.short.contains(letter))
            .is_some_and(|index| index + 1 == option.len())
    }

    /// The command behind this launcher, given everything after its name.
    fn command<'a, S: AsRef<str>>(&self, mut words: &'a [S]) -> &'a [S] {
        while let Some((option, rest)) = words.split_first() {
            let option = option.as_ref();
            if !option.starts_with('-') {
                break;
            }
            words = rest;
            if option == "--" {
                break;
            }
            if self.value_follows(option) {
                words = words.get(1..).unwrap_or_default();
            }
        }
        words.get(self.arguments..).unwrap_or_default()
    }
}

/// `command` as it is written and, when it continues lines, as it reads with
/// those lines joined.
///
/// Joining can hide a command, because a comment or an escaped backslash may
/// end a line the same way without continuing it. Whoever looks for a command
/// has to check every reading.
pub(crate) fn readings(command: &str) -> impl Iterator<Item = Cow<'_, str>> {
    // Bash continues a line with a backslash, and PowerShell with a backtick.
    let joined = ["\\\n", "`\n", "`\r\n"]
        .into_iter()
        .filter(move |line_end| command.contains(*line_end))
        .map(move |line_end| Cow::Owned(command.replace(line_end, "")));
    std::iter::once(Cow::Borrowed(command)).chain(joined)
}

/// Every place in the simple command `words` where a command starts.
///
/// `CI=1 sudo -u ci rm x` starts as a whole, at `sudo`, and at `rm`. The last
/// place is the program that runs in the end, or empty when there is none.
pub(crate) fn command_starts<S: AsRef<str>>(words: &[S]) -> impl Iterator<Item = &[S]> {
    std::iter::successors(Some(words), |&words| behind_first_word(words))
}

/// The command behind the keyword, assignment, or launcher that `words` start
/// with. `None` means that they start with the program itself.
fn behind_first_word<S: AsRef<str>>(words: &[S]) -> Option<&[S]> {
    let (first, rest) = words.split_first()?;
    let first = unquoted(first.as_ref());
    if matches!(
        first,
        "!" | "{" | "do" | "elif" | "else" | "if" | "then" | "until" | "while"
    ) || FIND_ACTIONS.contains(&first)
        || is_assignment(first)
    {
        return Some(rest);
    }
    if let Some(script) = shell_script(words) {
        return Some(script);
    }
    let name = program_name(first);
    if let Some((_, options)) = COMMAND_OPTIONS
        .iter()
        .find(|(program, _)| same_program(program, name))
    {
        let option = rest.iter().position(|word| {
            options
                .iter()
                .any(|option| option.eq_ignore_ascii_case(word.as_ref()))
        })?;
        return rest.get(option + 1..);
    }
    if same_program(name, "command") && rest.first().is_some_and(|word| looks_up(word.as_ref())) {
        return None;
    }
    LAUNCHERS
        .iter()
        .find(|launcher| same_program(launcher.name, name))
        .map(|launcher| launcher.command(rest))
}

/// The script that `words` hand to a shell with `-c`.
pub(crate) fn shell_script<S: AsRef<str>>(words: &[S]) -> Option<&[S]> {
    let (program, mut words) = words.split_first()?;
    let name = program_name(program.as_ref());
    if !["ash", "bash", "dash", "ksh", "sh", "zsh"]
        .iter()
        .any(|shell| same_program(shell, name))
    {
        return None;
    }
    let mut runs_script = false;
    while let Some(option) = words.first().map(|word| word.as_ref())
        && option.starts_with(['-', '+'])
    {
        words = &words[1..];
        if option.starts_with("--") {
            continue;
        }
        runs_script |= option.contains('c');
        // `-o pipefail` and `-O extglob` name a setting in the next word.
        if option.ends_with(['o', 'O']) {
            words = words.get(1..).unwrap_or_default();
        }
    }
    runs_script.then_some(words)
}

/// Whether this option makes `command` print where a program is instead of
/// running it.
fn looks_up(option: &str) -> bool {
    option.starts_with('-') && !option.starts_with("--") && option.contains(['v', 'V'])
}

fn is_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let name = name.strip_suffix('+').unwrap_or(name);
    let mut bytes = name.bytes();
    bytes
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
}

/// `word` without the quotes around it and the backslash that bypasses an
/// alias. A word of `bash -c "rm x"` has a quote on one side only.
pub(crate) fn unquoted(word: &str) -> &str {
    let word = word.trim_matches(['"', '\'']);
    word.strip_prefix('\\').unwrap_or(word)
}

/// The name of the program that `word` starts, without quotes, its folder, and
/// `.exe`.
pub(crate) fn program_name(word: &str) -> &str {
    let word = unquoted(word);
    let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
    name.strip_suffix(".exe")
        .or_else(|| name.strip_suffix(".EXE"))
        .unwrap_or(name)
}

/// Whether two names start the same program. `RM` finds `rm` where file names
/// ignore letter case.
pub(crate) fn same_program(left: &str, right: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        left.eq_ignore_ascii_case(right)
    } else {
        left == right
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The program decides what a rule or a reviewer sees, so a value that is
    /// mistaken for the program hides the command behind it.
    #[test]
    fn the_program_is_found_behind_what_comes_before_it() {
        for (command, program) in [
            ("rm -rf x", "rm"),
            ("FOO=1 PATH+=:/x rm x", "rm"),
            ("if ! rm x", "rm"),
            ("{ rm x", "rm"),
            ("sudo rm x", "rm"),
            ("sudo -nu ci --group ops FOO=1 rm x", "rm"),
            ("sudo -uci -- rm x", "rm"),
            ("env -i -u HOME FOO=1 rm x", "rm"),
            ("env -S rm x", "rm"),
            ("/usr/bin/timeout -s KILL --kill-after=5 10 rm x", "rm"),
            ("nice -n 5 rm x", "rm"),
            ("nice -5 rm x", "rm"),
            ("xargs -0 -I {} -P4 rm {}", "rm"),
            ("find . -name x -exec rm {} +", "rm"),
            ("bash -euo pipefail -c rm x", "rm"),
            ("sh -c -e rm x", "rm"),
            ("time -p nohup stdbuf -oL rm x", "rm"),
            ("cmd.exe /d /C rm x", "rm"),
            ("pwsh -NoProfile -Command rm x", "rm"),
            // These run something else, or nothing, and only mention `rm`.
            ("sudo -u rm ls", "ls"),
            ("timeout 5 echo rm", "echo"),
            ("xargs -n 1 echo rm", "echo"),
            ("bash rm", "bash"),
            ("find . -name rm", "find"),
            ("command -v rm", "command"),
        ] {
            let words = command.split(' ').collect::<Vec<_>>();
            let start = command_starts(&words).last().unwrap_or_default();
            assert_eq!(
                start.first().map(|word| program_name(word)),
                Some(program),
                "{command}"
            );
        }
    }
}
