//! The shell that runs commands on the local machine.
//!
//! Unix runs `bash -c` to inherit the parent environment without reloading
//! login profiles for every command. Local Windows sessions prefer Git Bash
//! or another native Windows bash and fall back to Windows PowerShell. Windows
//! MXC sessions use Windows PowerShell, including for escalations
//! approved by the user, so a retried command keeps its syntax.
//!
//! A Windows bash is an MSYS2 program, which reads its command line with
//! Cygwin's rules rather than the C runtime's that Rust quotes for: inside a
//! quoted argument it turns `\\` into `\`. A command therefore never reaches
//! it as a command-line argument unchanged. The local executor hands it over
//! in an environment variable ([`ToolShell::command`]).

#[cfg(windows)]
use std::ffi::{OsStr, OsString};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

use agent_sandbox::POWERSHELL_UTF8_PREFIX;
use portable_pty::CommandBuilder;
use tokio::process::Command;

use crate::runtime::tool_command::CommandConfinement;

/// Which kind of shell runs commands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ToolShellKind {
    /// `bash -c` on Unix.
    #[cfg_attr(windows, allow(dead_code))]
    UnixBash,
    /// A Windows `bash.exe`, such as Git Bash, run with `-c`.
    #[cfg_attr(not(windows), allow(dead_code))]
    WindowsBash,
    /// Windows PowerShell (`powershell.exe`) for MXC and local fallback.
    #[cfg_attr(not(windows), allow(dead_code))]
    WindowsPowerShell,
}

/// The shell that runs commands, and how the model is told about it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ToolShell {
    kind: ToolShellKind,
    program: PathBuf,
    /// `std::env::consts::OS` of the machine the shell runs on.
    os: &'static str,
}

/// The environment variable that carries a command to a Windows bash.
const WINDOWS_BASH_COMMAND_VARIABLE: &str = "VANORA_SHELL_COMMAND";

/// What a Windows bash runs: the command in
/// [`WINDOWS_BASH_COMMAND_VARIABLE`], after unsetting the variable so the
/// command's own processes do not inherit it. The expansion happens before
/// `eval` reads the text, so the command follows the `unset` on its first
/// line and keeps its line numbers.
const WINDOWS_BASH_SCRIPT: &str = r#"eval "unset VANORA_SHELL_COMMAND; $VANORA_SHELL_COMMAND""#;

const POWERSHELL_SYNTAX: &str = "PowerShell 5.1 separates commands with `;` and does not support `&&` or `||`. Environment assignments use `$env:NAME = \"value\"`. Cmdlets include Get-ChildItem.";

/// `CREATE_NO_WINDOW`: the process gets a console of its own, without a
/// window, instead of sharing Vanora's.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// The arguments and environment that hand a command to a shell.
struct ShellInvocation {
    args: Vec<String>,
    environment: Option<(&'static str, String)>,
}

/// A process that runs `command` in the Windows bash `program`, which reads
/// it from the environment (see the module documentation).
#[cfg(windows)]
pub(crate) fn windows_bash_command(program: &Path, command: &str) -> Command {
    let mut process = Command::new(program);
    process
        .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
        .args(["-c", WINDOWS_BASH_SCRIPT])
        .env(WINDOWS_BASH_COMMAND_VARIABLE, command);
    process
}

/// The shell for an unconfined session, resolved once.
pub(crate) fn tool_shell() -> &'static ToolShell {
    static SHELL: OnceLock<ToolShell> = OnceLock::new();
    SHELL.get_or_init(ToolShell::from_environment)
}

impl ToolShell {
    /// The one shell of a session with this confinement. A sandboxed session
    /// keeps it for a command approved to run outside the sandbox.
    pub(crate) fn for_confinement(confinement: CommandConfinement) -> &'static Self {
        #[cfg(windows)]
        if confinement.is_sandboxed() {
            // Use the same native shell as the MXC capability probe.
            static SHELL: OnceLock<ToolShell> = OnceLock::new();
            return SHELL.get_or_init(|| Self {
                kind: ToolShellKind::WindowsPowerShell,
                program: agent_sandbox::default_shell_program(),
                os: "windows",
            });
        }
        #[cfg(not(windows))]
        let _ = confinement;
        tool_shell()
    }

    fn from_environment() -> Self {
        #[cfg(windows)]
        {
            Self::resolve_windows(|name| std::env::var_os(name), Path::is_file)
        }
        #[cfg(not(windows))]
        {
            Self {
                kind: ToolShellKind::UnixBash,
                program: PathBuf::from("bash"),
                os: std::env::consts::OS,
            }
        }
    }

    /// The first [`windows_bash_candidates`] entry that `is_file` accepts and
    /// that is not a WSL launcher, or Windows PowerShell when there is none.
    ///
    /// WSL's `bash.exe` runs the command inside Linux, where the Windows
    /// working directory, paths and programs are not what the model sees, so
    /// it is never used for tools.
    #[cfg(windows)]
    fn resolve_windows(
        var: impl Fn(&str) -> Option<OsString>,
        is_file: impl Fn(&Path) -> bool,
    ) -> Self {
        let system_root = var("SystemRoot");
        let bash = windows_bash_candidates(&var)
            .into_iter()
            .find(|path| !is_wsl_bash_launcher(path, system_root.as_deref()) && is_file(path));
        match bash {
            Some(program) => Self {
                kind: ToolShellKind::WindowsBash,
                program,
                os: "windows",
            },
            None => Self {
                kind: ToolShellKind::WindowsPowerShell,
                program: PathBuf::from("powershell"),
                os: "windows",
            },
        }
    }

    pub(crate) fn kind(&self) -> ToolShellKind {
        self.kind
    }

    #[cfg(windows)]
    pub(crate) fn program(&self) -> &Path {
        &self.program
    }

    /// The arguments that run `command`, and the environment variable that
    /// carries it when it is not one of them.
    fn invocation(&self, command: &str) -> ShellInvocation {
        match self.kind {
            ToolShellKind::UnixBash => ShellInvocation {
                args: vec!["-c".to_owned(), command.to_owned()],
                environment: None,
            },
            // A login shell reads Git Bash's profile scripts, which takes
            // about a second per command; `-c` already has the MSYS tools on
            // PATH. See the module documentation for why the command travels
            // in the environment.
            ToolShellKind::WindowsBash => ShellInvocation {
                args: vec!["-c".to_owned(), WINDOWS_BASH_SCRIPT.to_owned()],
                environment: Some((WINDOWS_BASH_COMMAND_VARIABLE, command.to_owned())),
            },
            ToolShellKind::WindowsPowerShell => ShellInvocation {
                args: vec![
                    "-NoProfile".to_owned(),
                    "-Command".to_owned(),
                    format!("{POWERSHELL_UTF8_PREFIX}{command}"),
                ],
                environment: None,
            },
        }
    }

    /// A process that runs `command` in this shell.
    pub(crate) fn command(&self, command: &str) -> Command {
        let invocation = self.invocation(command);
        let mut process = Command::new(&self.program);
        process.env_remove(crate::runtime::OSC7577_TOKEN_ENV);
        process.args(invocation.args);
        if let Some((name, value)) = invocation.environment {
            process.env(name, value);
        }
        process
    }

    /// The Windows process creation flags a command with pipes needs.
    /// PowerShell gets a console of its own, so switching its encoding to
    /// UTF-8 does not switch the code page of the terminal Vanora runs in,
    /// which would outlast Vanora.
    #[cfg(windows)]
    pub(crate) fn creation_flags(&self) -> u32 {
        match self.kind {
            ToolShellKind::WindowsPowerShell => CREATE_NO_WINDOW,
            _ => 0,
        }
    }

    /// A PTY process that runs `command` in this shell.
    pub(crate) fn pty_command(&self, command: &str) -> CommandBuilder {
        let invocation = self.invocation(command);
        let mut builder = CommandBuilder::new(&self.program);
        builder.env_remove(crate::runtime::OSC7577_TOKEN_ENV);
        builder.args(invocation.args);
        if let Some((name, value)) = invocation.environment {
            builder.env(name, value);
        }
        builder
    }

    fn is_git_bash(&self) -> bool {
        self.kind == ToolShellKind::WindowsBash && is_git_for_windows_path(&self.program)
    }

    /// `path` as Windows spells it, if it is one that only this shell knows.
    ///
    /// In a Windows bash, `/c/repo` is `C:\repo`, and Git Bash keeps `/tmp` in
    /// the user's temporary folder. Commands print such paths, and the model
    /// passes them on to tools that open them without the shell. To Windows,
    /// they would name `\c\repo` and `\tmp` on the current drive.
    pub(crate) fn native_path(&self, path: &str) -> Option<String> {
        if self.kind != ToolShellKind::WindowsBash {
            return None;
        }
        // File tools accept a path with the `@` of a file mention.
        let path = path.strip_prefix('@').unwrap_or(path).strip_prefix('/')?;
        let (first, rest) = path.split_once('/').unwrap_or((path, ""));
        let rest = rest.trim_start_matches('/');
        if first.len() == 1 && first.starts_with(|name: char| name.is_ascii_alphabetic()) {
            return Some(format!("{}:/{rest}", first.to_ascii_uppercase()));
        }
        (first == "tmp" && self.is_git_bash()).then(|| {
            std::env::temp_dir()
                .join(rest)
                .to_string_lossy()
                .into_owned()
        })
    }

    /// The shell and platform, as in "Git Bash on Windows".
    fn shell_on_platform(&self) -> String {
        let shell = match self.kind {
            ToolShellKind::UnixBash => "bash",
            ToolShellKind::WindowsBash if self.is_git_bash() => "Git Bash",
            ToolShellKind::WindowsBash => "bash",
            ToolShellKind::WindowsPowerShell => "Windows PowerShell 5.1",
        };
        format!("{shell} on {}", os_display_name(self.os))
    }

    /// How to write commands for this shell, when the model's habits would
    /// otherwise go wrong.
    fn syntax_hint(&self) -> Option<&'static str> {
        match self.kind {
            ToolShellKind::UnixBash => None,
            ToolShellKind::WindowsBash if self.is_git_bash() => Some(
                "The shell accepts bash syntax and forward slashes; a Windows path such as C:\\repo is /c/repo or C:/repo there.",
            ),
            ToolShellKind::WindowsBash => Some("The shell accepts bash syntax."),
            ToolShellKind::WindowsPowerShell => Some(POWERSHELL_SYNTAX),
        }
    }

    /// The opening of the `bash` tool description.
    pub(crate) fn bash_tool_summary(&self) -> String {
        let mut summary = match self.kind {
            ToolShellKind::WindowsPowerShell => format!(
                "Run a command in {} with the working directory as its current directory. This tool is named bash, but it runs PowerShell.",
                self.shell_on_platform()
            ),
            _ => format!(
                "Run a command in {} with the working directory as its current directory.",
                self.shell_on_platform()
            ),
        };
        if let Some(hint) = self.syntax_hint() {
            summary.push(' ');
            summary.push_str(hint);
        }
        summary
    }

    /// The shell as the system prompt's environment section names it. The
    /// `bash` tool description explains the syntax.
    pub(crate) fn environment_name(&self) -> String {
        let mut name = self.shell_on_platform();
        if self.kind == ToolShellKind::WindowsPowerShell {
            name.push_str(". The bash tool runs PowerShell, not bash");
        }
        name
    }
}

pub(super) fn os_display_name(os: &str) -> &str {
    match os {
        "linux" => "Linux",
        "macos" => "macOS",
        "windows" => "Windows",
        "android" => "Android",
        "freebsd" => "FreeBSD",
        "openbsd" => "OpenBSD",
        "netbsd" => "NetBSD",
        other => other,
    }
}

/// Whether `path` lies in a Git for Windows installation, such as
/// `C:\Program Files\Git\bin\bash.exe`, a Scoop `...\apps\git\...` one or
/// `...\PortableGit\usr\bin\bash.exe`.
fn is_git_for_windows_path(path: &Path) -> bool {
    let path = path.to_string_lossy().replace('\\', "/");
    let Some((directory, _)) = path.rsplit_once('/') else {
        return false;
    };
    directory.split('/').any(|component| {
        component.eq_ignore_ascii_case("git") || component.eq_ignore_ascii_case("PortableGit")
    })
}

/// Windows `bash.exe` candidates in lookup order: Git for Windows under
/// `%ProgramFiles%` and `%ProgramFiles(x86)%`, then a Git for Windows
/// installed for the current user only, under `%LOCALAPPDATA%\Programs`, then
/// each absolute `PATH` directory, then the Git installation of each `PATH`
/// directory named `cmd`, which is the folder Git for Windows puts on `PATH`
/// by default. Relative `PATH` entries are skipped so a `bash.exe` in the
/// current directory is never run.
#[cfg(windows)]
pub(crate) fn windows_bash_candidates(var: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for name in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(directory) = var(name) {
            candidates.push(PathBuf::from(directory).join("Git\\bin\\bash.exe"));
        }
    }
    if let Some(directory) = var("LOCALAPPDATA") {
        candidates.push(PathBuf::from(directory).join("Programs\\Git\\bin\\bash.exe"));
    }
    let path = std::env::split_paths(&var("PATH").unwrap_or_default())
        .filter(|directory| directory.is_absolute())
        .collect::<Vec<_>>();
    candidates.extend(path.iter().map(|directory| directory.join("bash.exe")));
    candidates.extend(
        path.iter()
            .filter(|directory| {
                directory
                    .file_name()
                    .is_some_and(|name| name.eq_ignore_ascii_case("cmd"))
            })
            .filter_map(|directory| directory.parent())
            .map(|git| git.join("bin\\bash.exe")),
    );
    candidates
}

/// Whether `path` starts WSL rather than a Windows bash: the legacy
/// `System32\bash.exe` launcher or an app execution alias in `WindowsApps`.
#[cfg(windows)]
pub(crate) fn is_wsl_bash_launcher(path: &Path, system_root: Option<&OsStr>) -> bool {
    is_legacy_wsl_bash_path(path, system_root)
        || path
            .parent()
            .and_then(Path::file_name)
            .is_some_and(|directory| directory.eq_ignore_ascii_case("WindowsApps"))
}

/// Whether `path` is WSL's legacy `bash.exe` launcher under `system_root`
/// (`%SystemRoot%`), or under `X:\Windows` when the root is unknown.
#[cfg(windows)]
pub(crate) fn is_legacy_wsl_bash_path(path: &Path, system_root: Option<&OsStr>) -> bool {
    fn normalized(path: &Path) -> String {
        path.to_string_lossy()
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_ascii_lowercase()
    }

    let path = normalized(path);
    if let Some(system_root) = system_root {
        let root = PathBuf::from(system_root);
        return ["System32", "Sysnative"]
            .iter()
            .any(|directory| normalized(&root.join(directory).join("bash.exe")) == path);
    }

    [
        "\\windows\\system32\\bash.exe",
        "\\windows\\sysnative\\bash.exe",
    ]
    .iter()
    .any(|suffix| {
        path.len() == suffix.len() + 2
            && path.as_bytes().get(1) == Some(&b':')
            && path.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
            && path.ends_with(suffix)
    })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    fn shell(kind: ToolShellKind, program: &str, os: &'static str) -> ToolShell {
        ToolShell {
            kind,
            program: PathBuf::from(program),
            os,
        }
    }

    fn args(command: &Command) -> Vec<String> {
        command
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_bash_keeps_the_parent_environment_without_running_login_profiles()
    -> std::io::Result<()> {
        let home = tempfile::tempdir()?;
        std::fs::write(
            home.path().join(".bash_profile"),
            "export TOOL_ORIGIN=profile\n",
        )?;
        let output = tool_shell()
            .command(r#"printf '%s' "$TOOL_ORIGIN""#)
            .env("HOME", home.path())
            .env_remove("BASH_ENV")
            .env("TOOL_ORIGIN", "parent")
            .output()
            .await?;
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout), "parent");
        Ok(())
    }

    #[test]
    fn git_bash_is_named_and_gets_path_advice() {
        let git_bash = shell(
            ToolShellKind::WindowsBash,
            r"C:\Program Files\Git\bin\bash.exe",
            "windows",
        );
        let command = git_bash.command(r"ls -la C:\\repo");
        assert_eq!(args(&command), ["-c", WINDOWS_BASH_SCRIPT]);
        assert_eq!(
            command
                .as_std()
                .get_envs()
                .find(|(name, _)| *name == WINDOWS_BASH_COMMAND_VARIABLE)
                .and_then(|(_, value)| value),
            Some(OsStr::new(r"ls -la C:\\repo"))
        );
        let pty = git_bash.pty_command("ls");
        assert_eq!(
            pty.get_env(WINDOWS_BASH_COMMAND_VARIABLE),
            Some(OsStr::new("ls"))
        );
    }

    #[test]
    fn paths_that_only_a_windows_bash_knows_are_translated() {
        let git_bash = shell(
            ToolShellKind::WindowsBash,
            r"C:\Program Files\Git\bin\bash.exe",
            "windows",
        );
        let translated = |path: &str| git_bash.native_path(path);
        assert_eq!(translated("/c/repo/a.rs").as_deref(), Some("C:/repo/a.rs"));
        assert_eq!(translated("@/d").as_deref(), Some("D:/"));
        assert_eq!(
            translated("/tmp//out.log").map(PathBuf::from),
            Some(std::env::temp_dir().join("out.log"))
        );
        for native in ["src/a.rs", "C:/repo", "/usr/bin", "//server/share", "/"] {
            assert_eq!(translated(native), None, "{native}");
        }

        // PowerShell takes `/tmp` the way Windows does, and Linux has a real one.
        for other in [
            shell(ToolShellKind::WindowsPowerShell, "powershell", "windows"),
            shell(ToolShellKind::UnixBash, "bash", "linux"),
        ] {
            assert_eq!(other.native_path("/tmp/out.log"), None);
        }
    }

    #[test]
    fn powershell_fallback_says_it_is_not_bash() {
        let powershell = shell(ToolShellKind::WindowsPowerShell, "powershell", "windows");
        assert_eq!(
            args(&powershell.command("Get-Location")),
            [
                "-NoProfile".to_owned(),
                "-Command".to_owned(),
                format!("{POWERSHELL_UTF8_PREFIX}Get-Location")
            ]
        );
    }

    #[cfg(windows)]
    mod windows {
        use std::collections::HashMap;

        use super::*;

        /// An environment with `vars`, in which exactly the paths in `files`
        /// exist.
        fn resolve(vars: &[(&str, &str)], files: &[&str]) -> ToolShell {
            let vars: HashMap<String, OsString> = vars
                .iter()
                .map(|(name, value)| ((*name).to_owned(), OsString::from(value)))
                .collect();
            let files: Vec<String> = files.iter().map(|file| file.to_ascii_lowercase()).collect();
            ToolShell::resolve_windows(
                |name| vars.get(name).cloned(),
                |path| files.contains(&path.to_string_lossy().to_ascii_lowercase()),
            )
        }

        /// The Git for Windows under `%ProgramFiles%` is tried before the one
        /// under `%ProgramFiles(x86)%`, and either is used when it is the
        /// only one installed.
        #[test]
        fn git_bash_under_program_files_comes_first() {
            for (files, expected) in [
                (
                    &[
                        r"C:\Program Files\Git\bin\bash.exe",
                        r"C:\Program Files (x86)\Git\bin\bash.exe",
                        r"C:\msys64\usr\bin\bash.exe",
                    ][..],
                    r"C:\Program Files\Git\bin\bash.exe",
                ),
                (
                    &[r"C:\Program Files (x86)\Git\bin\bash.exe"][..],
                    r"C:\Program Files (x86)\Git\bin\bash.exe",
                ),
            ] {
                let shell = resolve(
                    &[
                        ("ProgramFiles", r"C:\Program Files"),
                        ("ProgramFiles(x86)", r"C:\Program Files (x86)"),
                        ("PATH", r"C:\msys64\usr\bin"),
                    ],
                    files,
                );
                assert_eq!(shell.kind(), ToolShellKind::WindowsBash);
                assert_eq!(shell.program(), Path::new(expected));
                assert!(shell.is_git_bash());
            }
        }

        #[test]
        fn bash_on_path_is_used_without_git_for_windows() {
            let shell = resolve(
                &[
                    ("ProgramFiles", r"C:\Program Files"),
                    ("PATH", r"C:\Tools;C:\msys64\usr\bin"),
                ],
                &[r"C:\msys64\usr\bin\bash.exe"],
            );
            assert_eq!(shell.kind(), ToolShellKind::WindowsBash);
            assert_eq!(shell.program(), Path::new(r"C:\msys64\usr\bin\bash.exe"));
            assert!(!shell.is_git_bash());
        }

        /// WSL launchers, and a machine without a usable bash, resolve to
        /// PowerShell.
        #[test]
        fn wsl_launchers_fall_back_to_powershell() {
            for (vars, files) in [
                (
                    &[
                        ("SystemRoot", r"C:\Windows"),
                        (
                            "PATH",
                            r"C:\Windows\System32;C:\Users\me\AppData\Local\Microsoft\WindowsApps",
                        ),
                    ][..],
                    &[
                        r"C:\Windows\System32\bash.exe",
                        r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
                    ][..],
                ),
                (&[("ProgramFiles", r"C:\Program Files")][..], &[][..]),
            ] {
                let shell = resolve(vars, files);
                assert_eq!(shell.kind(), ToolShellKind::WindowsPowerShell);
                assert_eq!(shell.program(), Path::new("powershell"));
            }
        }

        #[test]
        fn git_installed_for_the_current_user_is_found() {
            // Under %LOCALAPPDATA%\Programs, before any PATH entry.
            let shell = resolve(
                &[
                    ("ProgramFiles", r"C:\Program Files"),
                    ("LOCALAPPDATA", r"C:\Users\me\AppData\Local"),
                    ("PATH", r"C:\msys64\usr\bin"),
                ],
                &[
                    r"C:\Users\me\AppData\Local\Programs\Git\bin\bash.exe",
                    r"C:\msys64\usr\bin\bash.exe",
                ],
            );
            assert_eq!(
                shell.program(),
                Path::new(r"C:\Users\me\AppData\Local\Programs\Git\bin\bash.exe")
            );
            assert!(shell.is_git_bash());

            // Through the `cmd` folder Git for Windows puts on PATH.
            let shell = resolve(
                &[("PATH", r"C:\Windows\System32;D:\Tools\Git\cmd")],
                &[r"D:\Tools\Git\bin\bash.exe"],
            );
            assert_eq!(shell.program(), Path::new(r"D:\Tools\Git\bin\bash.exe"));
        }

        /// Windows PowerShell writes UTF-8, whatever the console's code page.
        #[tokio::test]
        async fn powershell_output_is_utf8() {
            let powershell = shell(ToolShellKind::WindowsPowerShell, "powershell", "windows");
            let mut command =
                powershell.command("Write-Output 'é€中'; [Console]::Error.Write('错')");
            command.creation_flags(powershell.creation_flags());
            let output = command.output().await.unwrap();
            assert_eq!(String::from_utf8(output.stdout).unwrap(), "é€中\r\n");
            assert_eq!(String::from_utf8(output.stderr).unwrap(), "错");
        }

        #[test]
        fn relative_path_entries_are_ignored() {
            let shell = resolve(&[("PATH", r".;tools")], &[r".\bash.exe", r"tools\bash.exe"]);
            assert_eq!(shell.kind(), ToolShellKind::WindowsPowerShell);
        }

        /// `%SystemRoot%` names which `System32\bash.exe` starts WSL, and a
        /// launcher under any drive's `X:\Windows` does when the root is
        /// unknown. Resolution never picks one, but does pick a bash that is
        /// not a launcher.
        #[test]
        fn legacy_wsl_launchers_are_skipped_when_resolving() {
            for (system_root, bash, expected) in [
                // Under the root's System32 or Sysnative, in any case.
                (
                    Some(r"D:\Win"),
                    r"D:\Win\System32\BASH.EXE",
                    ToolShellKind::WindowsPowerShell,
                ),
                (
                    Some(r"D:\Win"),
                    r"D:\Win\Sysnative\bash.exe",
                    ToolShellKind::WindowsPowerShell,
                ),
                // The same path under another root is just a bash.
                (
                    Some(r"D:\Win"),
                    r"C:\Windows\System32\bash.exe",
                    ToolShellKind::WindowsBash,
                ),
                // Without a root, X:\Windows names a launcher.
                (
                    None,
                    r"E:\Windows\System32\bash.exe",
                    ToolShellKind::WindowsPowerShell,
                ),
                (None, r"C:\Tools\bash.exe", ToolShellKind::WindowsBash),
            ] {
                let directory = Path::new(bash)
                    .parent()
                    .expect("a candidate has a parent")
                    .to_string_lossy()
                    .into_owned();
                let mut vars = vec![("PATH", directory.as_str())];
                vars.extend(system_root.map(|root| ("SystemRoot", root)));
                let shell = resolve(&vars, &[bash]);
                assert_eq!(shell.kind(), expected, "{bash} with {system_root:?}");
                if expected == ToolShellKind::WindowsBash {
                    assert_eq!(shell.program(), Path::new(bash), "{bash}");
                }
            }
        }

        /// Commands whose backslashes and quotes the MSYS2 runtime rereads,
        /// with what each prints when bash receives it unchanged.
        const ROUND_TRIPS: &[(&str, &str)] = &[
            (r"printf '%s\n' 'a\\b'", "a\\\\b\n"),
            (r#"printf '%s\n' "a\\b""#, "a\\b\n"),
            (r"printf '%s\n' a\\\b", "a\\b\n"),
            (r#"printf '%s\n' "x\"y" 'q"r'"#, "x\"y\nq\"r\n"),
            (r"printf 'C:\\Users\\me\n'", "C:\\Users\\me\n"),
            (r#"printf '%s\n' "end\\""#, "end\\\n"),
            (r"printf '%s\n' 'end\\'", "end\\\\\n"),
            (r"echo it\'s 中文 €", "it's 中文 €\n"),
            (
                "printf '%s\\n' '{a,b}' '*' \"two\nlines\"",
                "{a,b}\n*\ntwo\nlines\n",
            ),
        ];

        /// Git Bash, or `None` on a machine without it.
        fn git_bash() -> Option<&'static ToolShell> {
            let shell = tool_shell();
            (shell.kind() == ToolShellKind::WindowsBash).then_some(shell)
        }

        #[tokio::test]
        async fn git_bash_receives_commands_unchanged() {
            let Some(shell) = git_bash() else {
                return;
            };
            for (command, expected) in ROUND_TRIPS {
                let output = shell.command(command).output().await.unwrap();
                assert_eq!(
                    String::from_utf8_lossy(&output.stdout),
                    *expected,
                    "{command:?}: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
            }
            // The command's own processes do not see the variable.
            let output = shell
                .command("bash -c 'printf %s \"${VANORA_SHELL_COMMAND-unset}\"'")
                .output()
                .await
                .unwrap();
            assert_eq!(String::from_utf8_lossy(&output.stdout), "unset");
            let output = shell.command("exit 7").output().await.unwrap();
            assert_eq!(output.status.code(), Some(7));
        }

        #[test]
        fn this_machine_resolves_a_windows_shell() {
            let shell = tool_shell();
            assert_ne!(shell.kind(), ToolShellKind::UnixBash);
            if shell.kind() == ToolShellKind::WindowsBash {
                assert!(shell.program().is_absolute(), "{:?}", shell.program());
                assert!(shell.program().is_file(), "{:?}", shell.program());
            }
        }
    }

    #[test]
    fn shell_commands_strip_osc7577_token() {
        let shell = tool_shell();
        let command = shell.command("echo ok");
        let removed = command
            .as_std()
            .get_envs()
            .any(|(key, value)| key == crate::runtime::OSC7577_TOKEN_ENV && value.is_none());
        assert!(
            removed,
            "tool shell commands must explicitly remove OSC7577_TOKEN"
        );
    }
}
