//! Windows path handling, sandbox tool discovery, and Git trust.

use std::{
    ffi::OsStr,
    path::{Path, PathBuf},
};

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
/// folder. ProcessContainer receives access to the host rustup home only when it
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
/// the root itself or a parent ending in `/*`. Never import the global
/// ownership-check opt-out into the sandbox. Only the resolved repository
/// name may be passed to Git for a single command.
pub(crate) fn git_safe_directory_trusts(values: &[String], root: &Path) -> bool {
    let root = comparable(root);
    values.iter().any(|value| {
        if value == "*" {
            return false;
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
/// root covers. ProcessContainer cannot read such folders, so the program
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
        "vanora-sandbox: {} is on the user's PATH in a folder under their profile, which sandboxed commands cannot read. Add the folder to `toolRoots` in sandbox.json to make it available to new sessions.",
        unreachable.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn git_trust_is_scoped_to_the_named_root_or_parent_by_os() {
        let root = if cfg!(windows) {
            PathBuf::from(r"C:\Work\Repo")
        } else {
            PathBuf::from("/work/repo")
        };
        let trusts = |value: &str| git_safe_directory_trusts(&[value.to_owned()], &root);
        assert!(!trusts("*"));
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
    fn folders_of_other_owners_and_missing_ones_are_not_the_users() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(!owned_by_current_user(&dir.path().join("missing")));
        // The system folder belongs to TrustedInstaller and never to the user.
        let system32 = std::env::var_os("SystemRoot")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
            .join("System32");
        assert!(!owned_by_current_user(&system32));
        Ok(())
    }
}
