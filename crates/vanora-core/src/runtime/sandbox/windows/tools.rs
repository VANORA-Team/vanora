//! Windows installations that can be shared read-only with a ProcessContainer.
//! The caller filters the discovered local directories through host policy.

use super::path_is_within;
use std::{
    env, fs,
    path::{Path, PathBuf},
};

fn directories(parent: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<_> = fs::read_dir(parent)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
        .map(|entry| entry.path())
        .collect();
    entries.sort_by_cached_key(|path| {
        let version = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .split(|c: char| !c.is_ascii_digit())
            .filter_map(|s| s.parse::<u32>().ok())
            .collect::<Vec<_>>();
        std::cmp::Reverse(version)
    });
    entries
}

fn local_directory(path: &Path) -> bool {
    use std::path::{Component, Prefix};
    matches!(path.components().next(), Some(Component::Prefix(p)) if matches!(p.kind(), Prefix::Disk(_)))
        && path.is_absolute()
        && path.parent().is_some()
        && !path.components().any(|part| part == Component::ParentDir)
}

/// Take a snapshot of executable search paths at session creation. Directory
/// grants let a new executable in an existing bin directory work immediately.
/// System and Program Files entries already have their own MXC search rules.
fn path_roots(home: &Path, path: &std::ffi::OsStr) -> Vec<PathBuf> {
    let system: Vec<_> = ["ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(env::var_os)
        .map(PathBuf::from)
        .collect();
    let windows = env::var_os("SystemRoot").map(PathBuf::from);
    let temp = env::temp_dir();
    let mut roots = Vec::new();
    for dir in env::split_paths(path) {
        if !local_directory(&dir)
            || system.iter().any(|base| path_is_within(&dir, base))
            || windows.as_ref().is_some_and(|p| {
                path_is_within(p, &dir)
                    || path_is_within(&p.join("System32"), &dir)
                    || path_is_within(&p.join(r"System32\WindowsPowerShell\v1.0"), &dir)
            })
            || path_is_within(&dir, &home.join(r"AppData\Local\Microsoft\WindowsApps"))
        {
            continue;
        }
        let Ok(resolved) = dunce::canonicalize(&dir) else {
            continue;
        };
        if !local_directory(&resolved)
            || !resolved.is_dir()
            || path_is_within(home, &resolved)
            || path_is_within(&temp, &resolved)
            || path_is_within(&resolved, &temp)
            || [
                ".codex",
                ".npm",
                ".pki",
                ".terraform.d",
                ".tsh",
                ".brev",
                ".ssh",
                ".gnupg",
                ".aws",
                ".azure",
                ".kube",
                ".docker",
                ".config",
                ".vanora",
            ]
            .iter()
            .any(|name| path_is_within(&resolved, &home.join(name)))
            || [
                "Desktop",
                "Documents",
                "Downloads",
                "AppData",
                r"AppData\Roaming",
                r"AppData\Local",
            ]
            .iter()
            .any(|name| path_is_within(&home.join(name), &resolved))
            || roots
                .iter()
                .any(|p: &PathBuf| path_is_within(&resolved, p) && path_is_within(p, &resolved))
        {
            continue;
        }
        roots.push(resolved);
    }
    roots
}

/// These directories supply DLLs, SDKs and package data. Do not insert
/// their roots into PATH or give tools access to the rest of the profile.
pub(in crate::runtime::sandbox) fn platform_roots(home: &Path) -> Vec<PathBuf> {
    let mut roots: Vec<_> = [
        "SystemRoot",
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramData",
    ]
    .into_iter()
    .filter_map(env::var_os)
    .map(PathBuf::from)
    .collect();
    let scoop = env::var_os("SCOOP")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("scoop"));
    roots.push(scoop.join("apps"));
    roots.push(home.join(r"AppData\Local\Programs"));
    roots.retain(|p| local_directory(p));
    roots
}

pub(in crate::runtime::sandbox) fn installed(home: &Path) -> Vec<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    let mut roots = path_roots(home, &path);
    for location in [
        r".cargo\bin",
        r".local\bin",
        r".dotnet\tools",
        r"go\bin",
        r"scoop\shims",
        r"AppData\Roaming\npm",
    ] {
        let path = home.join(location);
        if path.is_dir() && !roots.iter().any(|root| path_is_within(&path, root)) {
            roots.push(path);
        }
    }
    if roots.iter().any(|p| p.join("cargo.exe").is_file()) {
        let rustup = env::var_os("RUSTUP_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".rustup"));
        if local_directory(&rustup) && rustup.join("toolchains").is_dir() {
            roots.push(rustup);
        }
        msvc(&mut roots);
    }
    let local = env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(r"AppData\Local"));
    let git = local.join(r"Programs\Git");
    if crate::runtime::tool_shell::tool_shell().program() == git.join(r"bin\bash.exe") {
        roots.push(git);
    }
    // Store app execution aliases cannot activate Python inside PSEC.
    let native_python = roots.iter().any(|p| p.join("python.exe").is_file())
        || env::split_paths(&path).any(|p| {
            local_directory(&p)
                && ["ProgramFiles", "ProgramFiles(x86)"]
                    .iter()
                    .filter_map(env::var_os)
                    .any(|base| path_is_within(&p, Path::new(&base)))
                && p.join("python.exe").is_file()
        });
    if !native_python {
        let python = directories(&local.join(r"Programs\Python"))
            .into_iter()
            .chain([home.join(r".cache\codex-runtimes\codex-primary-runtime\dependencies\python")])
            .find(|p| p.join("python.exe").is_file());
        roots.extend(python);
    }
    roots
}

fn installation(path: &Path, marker: &str) -> Option<PathBuf> {
    path.join(marker).is_file().then(|| path.to_owned())
}

fn msvc(roots: &mut Vec<PathBuf>) {
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x64"
    };
    let programs: Vec<_> = ["ProgramFiles", "ProgramFiles(x86)"]
        .into_iter()
        .filter_map(env::var_os)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .collect();
    let Some((linker, crt)) = programs
        .iter()
        .flat_map(|p| directories(&p.join("Microsoft Visual Studio")))
        .flat_map(|p| directories(&p))
        .flat_map(|p| directories(&p.join(r"VC\Tools\MSVC")))
        .find_map(|p| {
            Some((
                installation(
                    &p.join("bin").join(format!("Host{arch}")).join(arch),
                    "link.exe",
                )?,
                installation(&p.join("lib").join(arch), "libcmt.lib")?,
            ))
        })
    else {
        return;
    };
    let Some((um, ucrt)) = programs
        .iter()
        .flat_map(|p| directories(&p.join(r"Windows Kits\10\Lib")))
        .find_map(|p| {
            Some((
                installation(&p.join("um").join(arch), "kernel32.lib")?,
                installation(&p.join("ucrt").join(arch), "ucrt.lib")?,
            ))
        })
    else {
        return;
    };
    roots.extend([linker, crt, um, ucrt]);
}

/// Construct the PowerShell startup script once for the resolved policy.
pub(in crate::runtime::sandbox) fn bootstrap(roots: &[PathBuf]) -> String {
    let mut prefix = String::new();
    for key in [
        "ProgramFiles",
        "ProgramFiles(x86)",
        "ProgramW6432",
        "SystemDrive",
    ] {
        if let Ok(value) = env::var(key) {
            prefix.push_str(&format!("${{env:{key}}}='{}';", value.replace('\'', "''")));
        }
    }
    let libs = roots.iter().filter(|root| {
        ["libcmt.lib", "kernel32.lib", "ucrt.lib"]
            .iter()
            .any(|lib| root.join(lib).is_file())
    });
    if let Ok(paths) = env::join_paths(libs)
        && !paths.is_empty()
    {
        prefix.push_str(&format!(
            "$env:LIB='{}';",
            paths.to_string_lossy().replace('\'', "''")
        ));
        // A PATH shim such as BusyBox can also provide link.exe. Direct
        // Cargo to the matching VC linker without changing tool precedence.
        let (arch, bin) = if cfg!(target_arch = "aarch64") {
            ("AARCH64", r"bin\Hostarm64\arm64")
        } else {
            ("X86_64", r"bin\Hostx64\x64")
        };
        if let Some(dir) = roots
            .iter()
            .find(|p| p.ends_with(bin) && p.join("link.exe").is_file())
        {
            let linker = dir.join("link.exe").to_string_lossy().replace('\'', "''");
            prefix.push_str(&format!(
                "$env:CARGO_TARGET_{arch}_PC_WINDOWS_MSVC_LINKER='{linker}';"
            ));
        }
    }
    prefix.push_str(include_str!("bootstrap.ps1"));
    prefix.push('\n');
    prefix
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_path_directories_are_available_without_a_tool_name_allowlist() -> anyhow::Result<()> {
        let parent = tempfile::tempdir_in(env::current_dir()?)?;
        let home = dunce::canonicalize(parent.path())?;
        let first = home.join("new tool");
        let second = home.join("another bin");
        let private = home.join(".ssh");
        for dir in [&first, &second, &private] {
            fs::create_dir(dir)?;
        }
        let path = env::join_paths([Path::new("."), &first, &home, &private, &second, &first])?;
        assert_eq!(path_roots(&home, &path), [first, second]);
        Ok(())
    }
}
