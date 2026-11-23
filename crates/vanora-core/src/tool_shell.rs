//! The shell that runs commands on the local machine.
//!
//! The `bash` and `process` tools and the frontends' `!` commands all run
//! through [`tool_shell`]. Unix runs `bash -lc`. Windows runs Git Bash, or
//! another `bash.exe` that is not the WSL launcher, with `-c` when one is
//! installed, and Windows PowerShell otherwise. The tool descriptions and the
//! default system prompt name the shell resolved here, so the model writes
//! commands for the shell that runs them.
//!
//! Commands run through the session sandbox use the sandbox's own shell.

#[cfg(windows)]
use std::ffi::{OsStr, OsString};
use std::{
    path::{Path, PathBuf},
    sync::OnceLock,
};

use portable_pty::CommandBuilder;
use tokio::process::Command;

/// Which kind of shell runs commands.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ToolShellKind {
    /// `bash -lc` on Unix.
    #[cfg_attr(windows, allow(dead_code))]
    UnixBash,
    /// A Windows `bash.exe`, such as Git Bash, run with `-c`.
    #[cfg_attr(not(windows), allow(dead_code))]
    WindowsBash,
    /// Windows PowerShell (`powershell.exe`), used on Windows when no bash
    /// is installed.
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

/// The shell this process runs commands in, resolved once.
pub(crate) fn tool_shell() -> &'static ToolShell {
    static SHELL: OnceLock<ToolShell> = OnceLock::new();
    SHELL.get_or_init(ToolShell::from_environment)
}

impl ToolShell {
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

    #[cfg(test)]
    pub(crate) fn kind(&self) -> ToolShellKind {
        self.kind
    }

    #[cfg(test)]
    pub(crate) fn program(&self) -> &Path {
        &self.program
    }

    /// Arguments that come before the command text.
    fn leading_args(&self) -> &'static [&'static str] {
        match self.kind {
            ToolShellKind::UnixBash => &["-lc"],
            // A login shell reads Git Bash's profile scripts, which takes
            // about a second per command; `-c` already has the MSYS tools on
            // PATH.
            ToolShellKind::WindowsBash => &["-c"],
            ToolShellKind::WindowsPowerShell => &["-NoProfile", "-Command"],
        }
    }

    /// A process that runs `command` in this shell.
    pub(crate) fn command(&self, command: &str) -> Command {
        let mut process = Command::new(&self.program);
        process.args(self.leading_args()).arg(command);
        process
    }

    /// A PTY process that runs `command` in this shell.
    pub(crate) fn pty_command(&self, command: &str) -> CommandBuilder {
        let mut builder = CommandBuilder::new(&self.program);
        builder.args(self.leading_args());
        builder.arg(command);
        builder
    }

    fn is_git_bash(&self) -> bool {
        self.kind == ToolShellKind::WindowsBash && is_git_for_windows_path(&self.program)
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
                "Use bash syntax and forward slashes; a Windows path such as C:\\repo is /c/repo or C:/repo there.",
            ),
            ToolShellKind::WindowsBash => Some("Use bash syntax."),
            ToolShellKind::WindowsPowerShell => Some(
                "No bash is installed, so write PowerShell, not bash: separate commands with `;` because PowerShell 5.1 has no `&&` or `||`, set environment variables with `$env:NAME = \"value\"` instead of `export`, and use cmdlets such as Get-ChildItem instead of Unix flags like `ls -la`.",
            ),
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

    /// The description of the `process` tool's `command` argument.
    pub(crate) fn process_command_description(&self) -> String {
        format!("Command to start; it runs in {}.", self.shell_on_platform())
    }

    /// The default system prompt's sentence about where shell commands run.
    pub(crate) fn system_prompt_sentence(&self) -> String {
        let mut sentence = match self.kind {
            ToolShellKind::WindowsPowerShell => format!(
                "Shell commands, including those of the bash tool, run in {} with that directory as their current directory.",
                self.shell_on_platform()
            ),
            _ => format!(
                "Shell commands run in {} with that directory as their current directory.",
                self.shell_on_platform()
            ),
        };
        if let Some(hint) = self.syntax_hint() {
            sentence.push(' ');
            sentence.push_str(hint);
        }
        sentence
    }
}

fn os_display_name(os: &str) -> &str {
    match os {
        "linux" => "Linux",
        "macos" => "macOS",
        "windows" => "Windows",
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
/// `%ProgramFiles%` and `%ProgramFiles(x86)%`, then each absolute `PATH`
/// directory. Relative `PATH` entries are skipped so a `bash.exe` in the
/// current directory is never run.
#[cfg(windows)]
pub(crate) fn windows_bash_candidates(var: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let mut candidates = Vec::new();
    for name in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(directory) = var(name) {
            candidates.push(PathBuf::from(directory).join("Git\\bin\\bash.exe"));
        }
    }
    candidates.extend(
        std::env::split_paths(&var("PATH").unwrap_or_default())
            .filter(|directory| directory.is_absolute())
            .map(|directory| directory.join("bash.exe")),
    );
    candidates
}

/// Whether `path` starts WSL rather than a Windows bash: the legacy
/// `System32\bash.exe` launcher or an app execution alias in `WindowsApps`.
#[cfg(windows)]
fn is_wsl_bash_launcher(path: &Path, system_root: Option<&OsStr>) -> bool {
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

    #[test]
    fn unix_bash_runs_a_login_shell_and_names_the_platform() {
        let linux = shell(ToolShellKind::UnixBash, "bash", "linux");
        assert_eq!(args(&linux.command("echo hi")), ["-lc", "echo hi"]);
        assert_eq!(
            linux.bash_tool_summary(),
            "Run a command in bash on Linux with the working directory as its current directory."
        );
        assert_eq!(
            linux.system_prompt_sentence(),
            "Shell commands run in bash on Linux with that directory as their current directory."
        );
        let macos = shell(ToolShellKind::UnixBash, "bash", "macos");
        assert!(macos.bash_tool_summary().contains("bash on macOS"));
    }

    #[test]
    fn git_bash_is_named_and_gets_path_advice() {
        let git_bash = shell(
            ToolShellKind::WindowsBash,
            r"C:\Program Files\Git\bin\bash.exe",
            "windows",
        );
        assert_eq!(args(&git_bash.command("ls -la")), ["-c", "ls -la"]);
        let summary = git_bash.bash_tool_summary();
        assert!(summary.contains("Git Bash on Windows"), "{summary}");
        assert!(summary.contains("/c/repo"), "{summary}");
        assert!(!summary.contains("PowerShell"), "{summary}");
        assert!(
            git_bash
                .system_prompt_sentence()
                .starts_with("Shell commands run in Git Bash on Windows")
        );
        assert!(
            git_bash
                .process_command_description()
                .contains("Git Bash on Windows")
        );
    }

    #[test]
    fn another_windows_bash_is_called_bash() {
        let msys = shell(
            ToolShellKind::WindowsBash,
            r"C:\msys64\usr\bin\bash.exe",
            "windows",
        );
        let summary = msys.bash_tool_summary();
        assert!(summary.contains("in bash on Windows"), "{summary}");
        assert!(!summary.contains("Git Bash"), "{summary}");
    }

    #[test]
    fn powershell_fallback_says_it_is_not_bash() {
        let powershell = shell(ToolShellKind::WindowsPowerShell, "powershell", "windows");
        assert_eq!(
            args(&powershell.command("Get-Location")),
            ["-NoProfile", "-Command", "Get-Location"]
        );
        let summary = powershell.bash_tool_summary();
        assert!(
            summary.contains("Windows PowerShell 5.1 on Windows"),
            "{summary}"
        );
        assert!(
            summary.contains("named bash, but it runs PowerShell"),
            "{summary}"
        );
        assert!(summary.contains("`&&`"), "{summary}");
        assert!(summary.contains("$env:NAME"), "{summary}");
        let sentence = powershell.system_prompt_sentence();
        assert!(
            sentence.contains("including those of the bash tool"),
            "{sentence}"
        );
        assert!(sentence.contains("not bash"), "{sentence}");
    }

    #[test]
    fn git_for_windows_paths_are_recognized() {
        for path in [
            r"C:\Program Files\Git\bin\bash.exe",
            r"C:\Program Files\Git\usr\bin\bash.exe",
            r"D:\Tools\PortableGit\bin\bash.exe",
            r"C:\Users\me\scoop\apps\git\current\bin\bash.exe",
        ] {
            let path = path.replace('\\', std::path::MAIN_SEPARATOR_STR);
            assert!(is_git_for_windows_path(Path::new(&path)), "{path}");
        }
        for path in [
            r"C:\msys64\usr\bin\bash.exe",
            r"C:\cygwin64\bin\bash.exe",
            r"C:\Users\digit\msys64\usr\bin\bash.exe",
        ] {
            let path = path.replace('\\', std::path::MAIN_SEPARATOR_STR);
            assert!(!is_git_for_windows_path(Path::new(&path)), "{path}");
        }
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

        #[test]
        fn git_bash_under_program_files_comes_first() {
            let shell = resolve(
                &[
                    ("ProgramFiles", r"C:\Program Files"),
                    ("ProgramFiles(x86)", r"C:\Program Files (x86)"),
                    ("PATH", r"C:\msys64\usr\bin"),
                ],
                &[
                    r"C:\Program Files\Git\bin\bash.exe",
                    r"C:\Program Files (x86)\Git\bin\bash.exe",
                    r"C:\msys64\usr\bin\bash.exe",
                ],
            );
            assert_eq!(shell.kind(), ToolShellKind::WindowsBash);
            assert_eq!(
                shell.program(),
                Path::new(r"C:\Program Files\Git\bin\bash.exe")
            );
            assert!(shell.is_git_bash());
        }

        #[test]
        fn git_bash_under_program_files_x86_is_found() {
            let shell = resolve(
                &[
                    ("ProgramFiles", r"C:\Program Files"),
                    ("ProgramFiles(x86)", r"C:\Program Files (x86)"),
                ],
                &[r"C:\Program Files (x86)\Git\bin\bash.exe"],
            );
            assert_eq!(
                shell.program(),
                Path::new(r"C:\Program Files (x86)\Git\bin\bash.exe")
            );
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

        #[test]
        fn wsl_launchers_fall_back_to_powershell() {
            let shell = resolve(
                &[
                    ("SystemRoot", r"C:\Windows"),
                    (
                        "PATH",
                        r"C:\Windows\System32;C:\Users\me\AppData\Local\Microsoft\WindowsApps",
                    ),
                ],
                &[
                    r"C:\Windows\System32\bash.exe",
                    r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\bash.exe",
                ],
            );
            assert_eq!(shell.kind(), ToolShellKind::WindowsPowerShell);
            assert_eq!(shell.program(), Path::new("powershell"));
        }

        #[test]
        fn relative_path_entries_are_ignored() {
            let shell = resolve(&[("PATH", r".;tools")], &[r".\bash.exe", r"tools\bash.exe"]);
            assert_eq!(shell.kind(), ToolShellKind::WindowsPowerShell);
        }

        #[test]
        fn no_bash_falls_back_to_powershell() {
            let shell = resolve(&[("ProgramFiles", r"C:\Program Files")], &[]);
            assert_eq!(shell.kind(), ToolShellKind::WindowsPowerShell);
            assert!(shell.bash_tool_summary().contains("PowerShell"));
        }

        #[test]
        fn legacy_wsl_launcher_is_recognized_with_and_without_system_root() {
            let root = Some(OsStr::new(r"D:\Win"));
            assert!(is_legacy_wsl_bash_path(
                Path::new(r"d:\win\system32\BASH.EXE"),
                root
            ));
            assert!(is_legacy_wsl_bash_path(
                Path::new(r"D:\Win\Sysnative\bash.exe"),
                root
            ));
            assert!(!is_legacy_wsl_bash_path(
                Path::new(r"C:\Windows\System32\bash.exe"),
                root
            ));
            assert!(is_legacy_wsl_bash_path(
                Path::new(r"C:\Windows\System32\bash.exe"),
                None
            ));
            assert!(!is_legacy_wsl_bash_path(
                Path::new(r"C:\Program Files\Git\bin\bash.exe"),
                None
            ));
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
}
