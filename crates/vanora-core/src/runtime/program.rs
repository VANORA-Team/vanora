//! Finding the program that a configuration names, as a shell would.

use std::path::PathBuf;

/// The program to start for `name`, as in the `command` of an MCP or language
/// server.
///
/// Starting a program by its bare name finds only `name.exe` on Windows, while
/// npm and other installers put a `name.cmd` on `PATH`. The same configuration
/// has to work there too, so this returns the file that a shell would run.
/// Anything it does not find keeps its name, for the error to repeat.
pub(crate) fn resolve_program(name: &str) -> PathBuf {
    #[cfg(windows)]
    if let Some(program) = std::env::var_os("PATH").and_then(|path| find_on_path(name, &path)) {
        return program;
    }
    PathBuf::from(name)
}

/// The kinds of file that Windows can start as a process, in the order in
/// which a shell prefers them.
#[cfg(windows)]
const EXTENSIONS: [&str; 4] = ["com", "exe", "bat", "cmd"];

#[cfg(windows)]
fn find_on_path(name: &str, path: &std::ffi::OsStr) -> Option<PathBuf> {
    let has_extension = std::path::Path::new(name)
        .extension()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|known| EXTENSIONS.iter().any(|ext| known.eq_ignore_ascii_case(ext)));
    if has_extension || name.contains(['/', '\\', ':']) {
        return None;
    }
    std::env::split_paths(path)
        .filter(|folder| folder.is_absolute())
        .flat_map(|folder| EXTENSIONS.map(|ext| folder.join(format!("{name}.{ext}"))))
        .find(|program| program.is_file())
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    #[test]
    fn a_bare_name_finds_the_launcher_that_npm_installs() {
        let directory = tempfile::tempdir().unwrap();
        let (first, second) = (directory.path().join("a"), directory.path().join("b"));
        for folder in [&first, &second] {
            std::fs::create_dir(folder).unwrap();
        }
        // npm writes a script for Unix shells under the bare name, too.
        for file in ["server", "server.cmd"] {
            std::fs::write(first.join(file), "").unwrap();
        }
        std::fs::write(second.join("server.exe"), "").unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();
        assert_eq!(
            find_on_path("server", &path),
            Some(first.join("server.cmd"))
        );
        // A path or a full file name is what the configuration means.
        assert_eq!(find_on_path("server.cmd", &path), None);
        assert_eq!(find_on_path("./server", &path), None);
        assert_eq!(find_on_path("missing", &path), None);
    }
}
