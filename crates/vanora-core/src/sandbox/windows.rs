//! Windows-specific Git trust, tool-root hints and path helpers for Vanora.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

/// `path` for prefix comparisons: simplified, and on Windows lower case with
/// `\` separators and no trailing separator.
fn comparable(path: &Path) -> String {
    let path = dunce::simplified(path).to_string_lossy().into_owned();
    if cfg!(windows) {
        path.replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    } else {
        path.trim_end_matches('/').to_owned()
    }
}

/// Whether `path` is `root` or lies below it.
pub(crate) fn path_is_within(path: &Path, root: &Path) -> bool {
    let path = comparable(path);
    let root = comparable(root);
    let separator = if cfg!(windows) { '\\' } else { '/' };
    path == root || path.starts_with(&format!("{root}{separator}"))
}

/// `root` with a leading `~` expanded to `home`.
pub(crate) fn expand_home(root: &str, home: &Path) -> PathBuf {
    if root == "~" {
        return home.to_path_buf();
    }
    for prefix in ["~/", "~\\"] {
        if let Some(rest) = root.strip_prefix(prefix) {
            return home.join(rest);
        }
    }
    PathBuf::from(root)
}

/// The `RUSTUP_HOME` sandboxed commands get, if any.
///
/// rustup proxies such as `~\.cargo\bin\cargo.exe` find toolchains through
/// `RUSTUP_HOME`, which the sandbox otherwise points at an empty workspace
/// folder. The sandbox account can read the host's rustup home only when it
/// was granted as a tool root, so it is passed on only then.
pub(crate) fn rustup_home_for(
    rustup_home: Option<&OsStr>,
    home: &Path,
    tool_roots: &[String],
) -> Option<PathBuf> {
    let rustup_home = rustup_home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".rustup"));
    tool_roots
        .iter()
        .any(|root| path_is_within(&rustup_home, &expand_home(root, home)))
        .then_some(rustup_home)
}

/// The Git worktree that contains `directory`: the nearest folder with a
/// `.git` entry.
pub(crate) fn git_worktree_root(directory: &Path) -> Option<PathBuf> {
    directory
        .ancestors()
        .find(|candidate| candidate.join(".git").exists())
        .map(Path::to_path_buf)
}

/// The `safe.directory` values for a trusted worktree root: the root and the
/// repositories below it, spelled with `/` as Git compares them.
pub(crate) fn git_safe_directories(root: &Path) -> Vec<String> {
    let path = dunce::simplified(root).to_string_lossy().replace('\\', "/");
    let base = path.trim_end_matches('/').to_owned();
    vec![path, format!("{base}/*")]
}

/// The `safe.directory` values of the user's global Git configuration
/// (`~/.gitconfig` and `$XDG_CONFIG_HOME/git/config`), in the order Git reads
/// them, with an empty value clearing those before it as in Git. Includes
/// are not followed.
pub(crate) fn user_git_safe_directories(
    home: &Path,
    xdg_config_home: Option<&OsStr>,
) -> Vec<String> {
    let xdg = xdg_config_home
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".config"))
        .join("git")
        .join("config");
    let mut values = Vec::new();
    for file in [xdg, home.join(".gitconfig")] {
        if let Ok(text) = std::fs::read_to_string(&file) {
            for value in git_config_safe_directories(&text) {
                if value.is_empty() {
                    values.clear();
                } else {
                    values.push(value);
                }
            }
        }
    }
    values
}

/// The `directory` values of the `[safe]` sections of Git configuration
/// `text`. Enough of Git's syntax for this key: comments, quotes and the
/// escapes Git writes; a value continued over lines is skipped.
fn git_config_safe_directories(text: &str) -> Vec<String> {
    let mut in_safe = false;
    let mut values = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if let Some(section) = line.strip_prefix('[') {
            let name = section.split(']').next().unwrap_or_default().trim();
            in_safe = name.eq_ignore_ascii_case("safe");
            continue;
        }
        if !in_safe {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("directory") || value.trim_end().ends_with('\\') {
            continue;
        }
        let mut parsed = String::new();
        let mut quoted = false;
        let mut chars = value.trim().chars();
        while let Some(character) = chars.next() {
            match character {
                '"' => quoted = !quoted,
                '\\' => match chars.next() {
                    Some('t') => parsed.push('\t'),
                    Some('n') => parsed.push('\n'),
                    Some(other) => parsed.push(other),
                    None => {}
                },
                '#' | ';' if !quoted => break,
                other => parsed.push(other),
            }
        }
        values.push(parsed.trim_end().to_owned());
    }
    values
}

/// Whether Git's `safe.directory` `values` trust the repository at `root`:
/// a value `*`, the root itself, or a value ending in `/*` above it. Paths
/// compare without regard to case or separators, as Git for Windows does.
pub(crate) fn git_safe_directory_trusts(values: &[String], root: &Path) -> bool {
    let root = comparable(root);
    values.iter().any(|value| {
        if value == "*" {
            return true;
        }
        let value = expand_home(value, &home_for_git())
            .to_string_lossy()
            .into_owned();
        match value
            .strip_suffix("/*")
            .or_else(|| value.strip_suffix("\\*"))
        {
            Some(parent) => {
                let parent = comparable(Path::new(parent));
                root.starts_with(&format!("{parent}{}", std::path::MAIN_SEPARATOR))
            }
            None => comparable(Path::new(&value)) == root,
        }
    })
}

/// The home folder Git expands `~` to.
fn home_for_git() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

/// Whether the current user owns `path`, as Git checks before it uses a
/// repository. Unreadable owners count as someone else's.
#[cfg(windows)]
pub(crate) fn owned_by_current_user(path: &Path) -> bool {
    use std::{ffi::c_void, os::windows::ffi::OsStrExt, ptr};
    use windows_sys::Win32::{
        Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree},
        Security::{
            Authorization::{GetNamedSecurityInfoW, SE_FILE_OBJECT},
            EqualSid, GetTokenInformation, OWNER_SECURITY_INFORMATION, TOKEN_QUERY, TOKEN_USER,
            TokenUser,
        },
        System::Threading::{GetCurrentProcess, OpenProcessToken},
    };

    /// Frees what Win32 allocated with `LocalAlloc`.
    struct Local(*mut c_void);
    impl Drop for Local {
        fn drop(&mut self) {
            if !self.0.is_null() {
                unsafe { LocalFree(self.0) };
            }
        }
    }
    struct Token(HANDLE);
    impl Drop for Token {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    let wide = path
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    let mut owner = ptr::null_mut();
    let mut descriptor = ptr::null_mut();
    let status = unsafe {
        GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    // The owner points into the descriptor.
    let _descriptor = Local(descriptor);
    if status != ERROR_SUCCESS || owner.is_null() {
        return false;
    }
    let mut token = ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return false;
    }
    let token = Token(token);
    let mut needed = 0u32;
    unsafe { GetTokenInformation(token.0, TokenUser, ptr::null_mut(), 0, &mut needed) };
    // `u64` cells keep the SID pointer inside `TOKEN_USER` aligned.
    let mut buffer = vec![0u64; (needed as usize).div_ceil(8).max(1)];
    if unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            buffer.as_mut_ptr().cast(),
            (buffer.len() * 8) as u32,
            &mut needed,
        )
    } == 0
    {
        return false;
    }
    let user = unsafe { &*buffer.as_ptr().cast::<TOKEN_USER>() };
    unsafe { EqualSid(owner, user.User.Sid) != 0 }
}

#[cfg(not(windows))]
pub(crate) fn owned_by_current_user(_path: &Path) -> bool {
    false
}

/// The programs a shell reported it could not find in `output`: bash's
/// `name: command not found` and PowerShell's English `The term 'name' is
/// not recognized`. At most three, each once.
fn missing_programs(output: &str) -> Vec<String> {
    let patterns = [
        r"(?m)(?:^|: )([A-Za-z0-9][A-Za-z0-9._+-]*): command not found",
        r"The term '([A-Za-z0-9][A-Za-z0-9._+-]*)' is not recognized",
    ];
    let mut names: Vec<String> = Vec::new();
    for pattern in patterns {
        let pattern = regex::Regex::new(pattern).expect("valid missing-program pattern");
        for captures in pattern.captures_iter(output) {
            let name = captures[1].to_owned();
            if !names.iter().any(|known| known.eq_ignore_ascii_case(&name)) {
                names.push(name);
            }
        }
    }
    names.truncate(3);
    names
}

/// The folder of `PATH` that holds the program `name`, trying it as written
/// and with each `PATHEXT` extension.
fn find_on_path(name: &str, path: &OsStr, extensions: &[String]) -> Option<PathBuf> {
    std::env::split_paths(path).find(|folder| {
        folder.is_absolute()
            && std::iter::once("")
                .chain(extensions.iter().map(String::as_str))
                .any(|extension| folder.join(format!("{name}{extension}")).is_file())
    })
}

/// A note for a sandboxed command whose shell could not find a program that
/// the user's own `PATH` (`path`) has in a folder under `home` that no tool
/// root covers. The sandbox account cannot read such folders, so the program
/// is missing inside the sandbox only, and granting its folder fixes that.
pub(crate) fn missing_tool_hint(
    output: &str,
    path: Option<&OsStr>,
    home: &Path,
    tool_roots: &[String],
) -> Option<String> {
    let names = missing_programs(output);
    if names.is_empty() {
        return None;
    }
    let path = path?;
    let extensions = std::env::var("PATHEXT")
        .unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".to_owned())
        .split(';')
        .filter(|extension| !extension.is_empty())
        .map(str::to_owned)
        .collect::<Vec<_>>();
    let roots = tool_roots
        .iter()
        .map(|root| expand_home(root, home))
        .collect::<Vec<_>>();
    let unreachable = names
        .into_iter()
        .filter_map(|name| {
            let folder = find_on_path(&name, path, &extensions)?;
            (path_is_within(&folder, home)
                && !roots.iter().any(|root| path_is_within(&folder, root)))
            .then(|| format!("`{name}` ({})", folder.display()))
        })
        .collect::<Vec<_>>();
    if unreachable.is_empty() {
        return None;
    }
    Some(format!(
        "vanora-sandbox: {} is on the user's PATH in a folder under their profile, which sandboxed commands cannot read. `vanora sandbox suggest --add` (or `/sandbox suggest add`) grants the sandbox access to such tool folders.",
        unreachable.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::*;

    #[test]
    fn rustup_home_is_passed_only_when_a_tool_root_covers_it() {
        let home = if cfg!(windows) {
            PathBuf::from(r"C:\Users\me")
        } else {
            PathBuf::from("/home/me")
        };
        assert_eq!(rustup_home_for(None, &home, &[]), None);
        assert_eq!(
            rustup_home_for(None, &home, &["~/.rustup".to_owned()]),
            Some(home.join(".rustup"))
        );
        let explicit = home.join("toolchains");
        assert_eq!(
            rustup_home_for(
                Some(explicit.as_os_str()),
                &home,
                &[home.to_string_lossy().into_owned()]
            ),
            Some(explicit.clone())
        );
        assert_eq!(
            rustup_home_for(
                Some(explicit.as_os_str()),
                &home,
                &[home.join(".cargo").to_string_lossy().into_owned()]
            ),
            None
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_tool_root_matching_ignores_case_and_separators() {
        assert!(path_is_within(
            Path::new(r"C:\Users\Me\.RUSTUP"),
            Path::new("c:/users/me/")
        ));
        assert!(!path_is_within(
            Path::new(r"C:\Users\Meadow"),
            Path::new(r"C:\Users\Me")
        ));
    }

    #[test]
    fn git_safe_directories_cover_the_root_and_nested_repositories() {
        assert_eq!(
            git_safe_directories(Path::new(r"C:\work\repo")),
            if cfg!(windows) {
                vec!["C:/work/repo".to_owned(), "C:/work/repo/*".to_owned()]
            } else {
                vec![r"C:/work/repo".to_owned(), r"C:/work/repo/*".to_owned()]
            }
        );
    }

    #[test]
    fn missing_programs_are_read_from_bash_and_powershell_errors() {
        assert_eq!(
            missing_programs(
                "/usr/bin/bash: line 1: node: command not found\nbash: npm: command not found\n/usr/bin/bash: line 1: node: command not found\n"
            ),
            ["node", "npm"]
        );
        assert_eq!(
            missing_programs(
                "python : The term 'python' is not recognized as the name of a cmdlet"
            ),
            ["python"]
        );
        assert!(missing_programs("error: could not compile `x`").is_empty());
        assert!(missing_programs("bash: line 1: a b: command not found").is_empty());
    }

    #[test]
    fn a_missing_tool_under_the_profile_outside_the_tool_roots_gets_a_hint() -> Result<()> {
        let home = tempfile::tempdir()?;
        let tools = home.path().join("scoop").join("shims");
        let granted = home.path().join(".cargo").join("bin");
        std::fs::create_dir_all(&tools)?;
        std::fs::create_dir_all(&granted)?;
        let executable = if cfg!(windows) { "node.exe" } else { "node" };
        std::fs::write(tools.join(executable), b"")?;
        std::fs::write(
            granted.join(if cfg!(windows) { "cargo.exe" } else { "cargo" }),
            b"",
        )?;
        let path = std::env::join_paths([&granted, &tools])?;
        let roots = ["~/.cargo/bin".to_owned()];
        let hint = missing_tool_hint(
            "bash: line 1: node: command not found\nbash: line 1: cargo: command not found\nbash: line 1: absent: command not found",
            Some(&path),
            home.path(),
            &roots,
        )
        .expect("node is under the profile and not granted");
        assert!(hint.contains("`node`"), "{hint}");
        assert!(hint.contains(&tools.display().to_string()), "{hint}");
        assert!(hint.contains("vanora sandbox suggest --add"), "{hint}");
        // A granted tool is missing for another reason, and so is one that
        // is nowhere on the user's PATH.
        assert!(!hint.contains("cargo"), "{hint}");
        assert!(!hint.contains("absent"), "{hint}");
        assert_eq!(
            missing_tool_hint(
                "bash: line 1: cargo: command not found",
                Some(&path),
                home.path(),
                &roots
            ),
            None
        );
        Ok(())
    }

    #[test]
    fn safe_directories_are_read_from_the_safe_sections_of_git_configuration() {
        let text = "[user]\n\tdirectory = not-this\n[safe]\n\tdirectory = C:/work/repo\n\tdirectory = \"C:/with space/x\" # note\n\tDirectory=C:\\\\escaped\\\\path\n[Safe]\n\tdirectory =\n\tdirectory = *\n[core]\n\tdirectory = nor-this\n";
        assert_eq!(
            git_config_safe_directories(text),
            [
                "C:/work/repo",
                "C:/with space/x",
                r"C:\escaped\path",
                "",
                "*"
            ]
        );
    }

    #[test]
    fn the_users_global_safe_directories_are_read_in_order_and_an_empty_value_resets() -> Result<()>
    {
        let home = tempfile::tempdir()?;
        std::fs::create_dir_all(home.path().join(".config").join("git"))?;
        std::fs::write(
            home.path().join(".config").join("git").join("config"),
            "[safe]\n\tdirectory = /cleared\n",
        )?;
        std::fs::write(
            home.path().join(".gitconfig"),
            "[safe]\n\tdirectory =\n\tdirectory = /kept\n",
        )?;
        assert_eq!(user_git_safe_directories(home.path(), None), ["/kept"]);
        assert!(user_git_safe_directories(&home.path().join("missing"), None).is_empty());
        Ok(())
    }

    #[test]
    fn safe_directory_values_trust_the_root_by_name_wildcard_or_parent() {
        let root = if cfg!(windows) {
            PathBuf::from(r"C:\Work\Repo")
        } else {
            PathBuf::from("/work/repo")
        };
        let trusts = |value: &str| git_safe_directory_trusts(&[value.to_owned()], &root);
        assert!(trusts("*"));
        if cfg!(windows) {
            assert!(trusts("C:/work/repo"));
            assert!(trusts("c:/WORK/repo/"));
            assert!(trusts("C:/work/*"));
            assert!(!trusts("C:/work"));
            assert!(!trusts("C:/work/repo/*"));
            assert!(!trusts("C:/work/rep"));
        } else {
            assert!(trusts("/work/repo"));
            assert!(trusts("/work/*"));
            assert!(!trusts("/work"));
        }
        assert!(!git_safe_directory_trusts(&[], &root));
    }

    /// Whether a new folder is the user's depends on elevation (an elevated
    /// administrator's folders belong to Administrators), so only folders
    /// that are never the user's are checked here.
    #[cfg(windows)]
    #[test]
    fn folders_of_other_owners_and_missing_ones_are_not_the_users() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(!owned_by_current_user(&dir.path().join("missing")));
        // The system folder belongs to TrustedInstaller.
        use std::os::windows::ffi::OsStringExt as _;
        use windows_sys::Win32::{
            Foundation::MAX_PATH, System::SystemInformation::GetSystemDirectoryW,
        };
        let mut buffer = [0u16; MAX_PATH as usize];
        let length =
            unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
        assert!(length > 0 && length < buffer.len());
        let system = PathBuf::from(std::ffi::OsString::from_wide(&buffer[..length]));
        assert!(!owned_by_current_user(&system));
        Ok(())
    }

    #[test]
    fn the_git_root_is_the_nearest_folder_with_git() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let repo = dir.path().join("repo");
        let nested = repo.join("src").join("deep");
        std::fs::create_dir_all(&nested)?;
        std::fs::create_dir(repo.join(".git"))?;
        assert_eq!(git_worktree_root(&nested), Some(repo));
        Ok(())
    }
}
