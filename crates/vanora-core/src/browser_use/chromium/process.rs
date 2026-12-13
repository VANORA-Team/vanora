use std::{
    ffi::OsString,
    fs::File,
    io,
    path::{Path, PathBuf},
};

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(super) use unix::Process;
#[cfg(windows)]
pub(super) use windows::Process;

pub(super) struct Launched {
    pub process: Process,
    pub read: File,
    pub write: File,
}

pub(super) fn launch(path: &Path, args: &[OsString], owner: &File) -> io::Result<Launched> {
    #[cfg(unix)]
    let launched = unix::launch(path, args, owner);
    #[cfg(windows)]
    let launched = windows::launch(path, args, owner);
    launched
}

pub(super) fn find_chromium(path: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = path {
        return checked_executable(path);
    }

    #[cfg(target_os = "macos")]
    for path in [
        "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
        "/Applications/Chromium.app/Contents/MacOS/Chromium",
    ] {
        if let Some(path) = checked_executable(Path::new(path)) {
            return Some(path);
        }
    }

    #[cfg(windows)]
    for directory in ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
    {
        for path in [
            r"Google\Chrome\Application\chrome.exe",
            r"Chromium\Application\chrome.exe",
        ] {
            if let Some(path) = checked_executable(&Path::new(&directory).join(path)) {
                return Some(path);
            }
        }
    }

    #[cfg(windows)]
    let executables = ["chrome.exe", "chromium.exe"];
    #[cfg(not(windows))]
    let executables = [
        "chromium",
        "chromium-browser",
        "google-chrome",
        "google-chrome-stable",
    ];
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .filter(|directory| directory.is_absolute())
        .find_map(|directory| {
            executables
                .iter()
                .find_map(|program| checked_executable(&directory.join(program)))
        })
}

fn checked_executable(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() || !path.is_file() {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if path.metadata().ok()?.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    Some(path.to_owned())
}
