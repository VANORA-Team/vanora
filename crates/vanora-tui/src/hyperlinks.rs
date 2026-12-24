//! Clickable OSC 8 transcript links: the painted labels a press hits, the schemes a click opens,
//! and the platform command that hands the URL to the system browser.

use std::{
    borrow::Cow,
    env,
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use ratatui::text::Line;
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    grapheme_width, parse_osc8_sequence, terminal_escape_sequence_len, terminal_hyperlink_target,
};

/// Most link hits one painted frame records.
const MAX_HYPERLINK_HITS: usize = 4096;

/// Longest URL a hit carries; longer hrefs stay unlinked so a click cannot open a huge target.
const MAX_HYPERLINK_URL_LEN: usize = 4096;

/// One clickable link label painted on a transcript row.
///
/// `start_col..=end_col` covers every screen column the label occupies, so a press anywhere on the
/// label opens the link.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct HyperlinkHit {
    pub(crate) row: u16,
    pub(crate) start_col: u16,
    pub(crate) end_col: u16,
    pub(crate) url: String,
}

/// Records every link label `line` paints at screen `row`, clipped to `width` columns.
///
/// A label whose opening sequence has no closing sequence is not a hit, matching a painter that
/// only applies a link when it sees the whole pair. The columns count the label's graphemes the
/// same way the painter does: escape sequences take no column, wide graphemes take theirs.
pub(crate) fn line_hyperlink_hits(
    line: &Line<'_>,
    row: u16,
    width: u16,
    hits: &mut Vec<HyperlinkHit>,
) {
    let width = usize::from(width);
    let mut column = 0usize;
    let mut open: Option<(String, usize)> = None;
    for span in &line.spans {
        let mut rest = span.content.as_ref();
        while !rest.is_empty() {
            if let Some(len) = terminal_escape_sequence_len(rest) {
                let (sequence, tail) = rest.split_at(len);
                rest = tail;
                match parse_osc8_sequence(sequence) {
                    Some(Some(link)) => open = Some((link.url, column)),
                    Some(None) => {
                        if let Some((url, start)) = open.take() {
                            push_hyperlink_hit(hits, row, start, column, width, url);
                        }
                    }
                    None => {}
                }
                continue;
            }
            let grapheme = rest
                .graphemes(true)
                .next()
                .expect("a non-empty string has a grapheme");
            rest = &rest[grapheme.len()..];
            column = column.saturating_add(grapheme_width(grapheme));
        }
    }
}

/// Pushes the hit for a label that covers the columns `start..end`, coalescing adjacent hits for
/// the same URL on the same row, or drops it when empty, out of bounds, or past the hit cap.
pub(crate) fn push_hyperlink_hit(
    hits: &mut Vec<HyperlinkHit>,
    row: u16,
    start: usize,
    end: usize,
    width: usize,
    url: String,
) {
    if hits.len() >= MAX_HYPERLINK_HITS
        || url.is_empty()
        || url.len() > MAX_HYPERLINK_URL_LEN
        || start >= width
        || end <= start
    {
        return;
    }
    let end = end.min(width);
    let (Ok(start_col), Ok(end_col)) = (u16::try_from(start), u16::try_from(end - 1)) else {
        return;
    };
    if let Some(last) = hits.last_mut()
        && last.row == row
        && last.url == url
        && last.end_col.saturating_add(1) == start_col
    {
        last.end_col = end_col;
        return;
    }
    hits.push(HyperlinkHit {
        row,
        start_col,
        end_col,
        url,
    });
}

/// The link hit under a press at `row`/`column`.
pub(crate) fn hit_at(hits: &[HyperlinkHit], row: u16, column: u16) -> Option<&HyperlinkHit> {
    hits.iter()
        .find(|hit| hit.row == row && hit.start_col <= column && column <= hit.end_col)
}

/// What a clickable hyperlink opens when activated.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum OpenTarget<'a> {
    /// An `http`, `https`, or `mailto` URL handed to `$BROWSER` or the system URL handler.
    External(&'a str),
    /// A local filesystem path decoded from a safe `file://` URL, handed to the OS default app.
    LocalFile(PathBuf),
}

/// Classifies `url` into an openable external URL or local file path, rejecting unsafe schemes
/// and remote/UNC file shares.
pub(crate) fn classify_open_target(url: &str) -> Option<OpenTarget<'_>> {
    let target = terminal_hyperlink_target(url)?;
    if target
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("file://"))
    {
        let mut parsed = url::Url::parse(target).ok()?;
        if !matches!(parsed.host_str(), None | Some("") | Some("localhost")) {
            return None;
        }
        parsed.set_fragment(None);
        parsed.set_query(None);
        let path = parsed.to_file_path().ok()?;
        if let Some(std::path::Component::Prefix(prefix)) = path.components().next()
            && !matches!(
                prefix.kind(),
                std::path::Prefix::Disk(_) | std::path::Prefix::VerbatimDisk(_)
            )
        {
            return None;
        }
        let lossy = path.to_string_lossy();
        if lossy.starts_with("//") || lossy.starts_with("/\\") || lossy.starts_with(r"\\") {
            return None;
        }
        return Some(OpenTarget::LocalFile(path));
    }
    Some(OpenTarget::External(target))
}

/// The URL a click may open, or `None` for unsupported or unsafe targets.
///
/// Supports `http`, `https`, `mailto`, and safe local `file://` targets.
pub(crate) fn openable_url(url: &str) -> Option<&str> {
    classify_open_target(url).map(|_| url)
}

/// Encodes a link whose target and single-line label have no terminal escapes.
pub(crate) fn osc8_label(url: &str, label: &str) -> Option<String> {
    if url.is_empty() || url.len() > MAX_HYPERLINK_URL_LEN || url.chars().any(char::is_control) {
        return None;
    }
    Some(format!("\x1b]8;;{url}\x1b\\{label}\x1b]8;;\x1b\\"))
}

/// The system opener a URL is handed to.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OpenPlatform {
    Linux,
    Termux,
    MacOs,
    Windows,
}

/// The program and arguments that hand `url` to the system browser.
#[derive(Clone, Debug, Eq, PartialEq)]
struct OpenCommand<'a> {
    program: &'static str,
    args: Vec<&'a str>,
}

fn open_command(platform: OpenPlatform, url: &str) -> OpenCommand<'_> {
    match platform {
        OpenPlatform::Linux => OpenCommand {
            program: "xdg-open",
            args: vec![url],
        },
        OpenPlatform::Termux => OpenCommand {
            program: "termux-open-url",
            args: vec![url],
        },
        OpenPlatform::MacOs => OpenCommand {
            program: "open",
            args: vec![url],
        },
        OpenPlatform::Windows => OpenCommand {
            program: "rundll32",
            args: vec!["url.dll,FileProtocolHandler", url],
        },
    }
}

fn current_platform() -> Option<OpenPlatform> {
    if cfg!(target_os = "android") {
        vanora_core::runtime::is_termux().then_some(OpenPlatform::Termux)
    } else if cfg!(target_os = "macos") {
        Some(OpenPlatform::MacOs)
    } else if cfg!(target_os = "windows") {
        Some(OpenPlatform::Windows)
    } else {
        Some(OpenPlatform::Linux)
    }
}

/// Opens `url` in the system browser (or default desktop handler for local `file://` targets)
/// without waiting for it.
///
/// Unsupported or unsafe URLs are ignored, and errors report why the target could not be opened.
pub(crate) fn open_url(url: &str) -> Result<(), String> {
    match classify_open_target(url) {
        Some(OpenTarget::External(url)) => launch_url(url),
        Some(OpenTarget::LocalFile(path)) => {
            if !path.exists() {
                return Err(format!("File not found: {}", path.display()));
            }
            launch_local_file(&path)
        }
        None => Ok(()),
    }
}

/// Whether clicking `url` can invoke a local desktop handler from this process.
pub(crate) fn can_open_target_locally(url: &str) -> bool {
    #[cfg(test)]
    if let Some(value) = LOCAL_OPEN_OVERRIDE.with(std::cell::Cell::get) {
        return value;
    }
    match classify_open_target(url) {
        Some(OpenTarget::LocalFile(_)) => {
            can_open_file_with_env(|name| env::var_os(name), current_platform())
        }
        Some(OpenTarget::External(_)) => can_open_browser_locally(),
        None => true,
    }
}

/// Override local-open detection for one test on this thread.
#[cfg(test)]
pub(crate) fn with_local_open_override<T>(value: bool, f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            LOCAL_OPEN_OVERRIDE.with(|cell| cell.set(None));
        }
    }
    LOCAL_OPEN_OVERRIDE.with(|cell| cell.set(Some(value)));
    let _reset = Reset;
    f()
}

#[cfg(test)]
thread_local! {
    static LOCAL_OPEN_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Label and text copied to the clipboard when a click falls back to copying on a remote session.
pub(crate) fn clipboard_fallback_for_url(url: &str) -> (&'static str, Cow<'_, str>) {
    match classify_open_target(url) {
        Some(OpenTarget::LocalFile(path)) => {
            ("path", Cow::Owned(path.to_string_lossy().into_owned()))
        }
        _ => ("link", Cow::Borrowed(url)),
    }
}

/// Hands a target from a successfully written export to the system's file handler.
pub(crate) fn open_export_url(url: &str) -> Result<(), String> {
    launch_url(url)
}

/// Returns `$BROWSER` when it names a single executable path or binary without
/// whitespace or control characters so it can be launched directly without a
/// shell.
fn browser_command_from_env(value: Option<&OsStr>) -> Option<OsString> {
    let trimmed = value?.to_str()?.trim();
    if trimmed.is_empty()
        || trimmed
            .chars()
            .any(|ch| ch.is_ascii_whitespace() || ch.is_control())
    {
        return None;
    }
    Some(OsString::from(trimmed))
}

/// Whether this process can reach a browser on the user's side: either via a
/// configured `$BROWSER` / VS Code remote bridge, or on a local desktop session.
/// Plain SSH, WezTerm remote mux, and headless Linux sessions without a bridge
/// return `false` so clicks and `/login` avoid spawning a dead remote opener.
pub(crate) fn can_open_browser_locally() -> bool {
    can_open_browser_with_env(|name| env::var_os(name), current_platform())
}

fn can_open_browser_with_env(
    read_env: impl Fn(&str) -> Option<OsString>,
    platform: Option<OpenPlatform>,
) -> bool {
    let has_non_empty = |name: &str| read_env(name).is_some_and(|value| !value.is_empty());
    if browser_command_from_env(read_env("BROWSER").as_deref()).is_some()
        || has_non_empty("VSCODE_IPC_HOOK_CLI")
    {
        return true;
    }
    can_open_file_with_env(read_env, platform)
}

fn can_open_file_with_env(
    read_env: impl Fn(&str) -> Option<OsString>,
    platform: Option<OpenPlatform>,
) -> bool {
    let has_non_empty = |name: &str| read_env(name).is_some_and(|value| !value.is_empty());
    if ["SSH_CONNECTION", "SSH_CLIENT", "SSH_TTY", "MOSH_CONNECTION"]
        .into_iter()
        .any(has_non_empty)
    {
        return false;
    }
    if read_env("WEZTERM_UNIX_SOCKET").is_some_and(|value| {
        !value.is_empty()
            && !Path::new(&value)
                .file_name()
                .and_then(OsStr::to_str)
                .is_some_and(|name| name.starts_with("gui-sock"))
    }) {
        return false;
    }
    match platform {
        Some(OpenPlatform::Linux) => [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "TERMUX_VERSION",
            "WSL_DISTRO_NAME",
            "WSL_INTEROP",
        ]
        .into_iter()
        .any(has_non_empty),
        Some(OpenPlatform::Termux | OpenPlatform::MacOs | OpenPlatform::Windows) => true,
        None => false,
    }
}

/// Whether opening an OSC 8 link directly from the terminal requires holding
/// `Shift` to bypass TUI mouse capture: WezTerm intercepts bare `Ctrl+click` /
/// `Cmd+click` while mouse reporting is active (`BypassMouseReportingModifiers`
/// defaults to `SHIFT`), and over remote SSH without a browser bridge only the
/// outer terminal can open links locally.
pub(crate) fn uses_shift_click_to_open() -> bool {
    uses_shift_click_with_env(|name| env::var_os(name), current_platform())
}

fn uses_shift_click_with_env(
    read_env: impl Fn(&str) -> Option<OsString>,
    platform: Option<OpenPlatform>,
) -> bool {
    let is_wezterm = read_env("TERM_PROGRAM")
        .and_then(|value| value.into_string().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("WezTerm"))
        || read_env("WEZTERM_EXECUTABLE").is_some_and(|value| !value.is_empty())
        || read_env("WEZTERM_UNIX_SOCKET").is_some_and(|value| !value.is_empty());
    is_wezterm || !can_open_browser_with_env(&read_env, platform)
}

fn launch_local_file(path: &Path) -> Result<(), String> {
    let platform = current_platform().ok_or("Opening files on Android requires Termux")?;
    let mut command = match platform {
        OpenPlatform::Linux => {
            let mut cmd = Command::new("xdg-open");
            cmd.arg(path);
            cmd
        }
        OpenPlatform::Termux => {
            let mut cmd = Command::new("termux-open");
            cmd.arg(path);
            cmd
        }
        OpenPlatform::MacOs => {
            let mut cmd = Command::new("open");
            cmd.arg(path);
            cmd
        }
        OpenPlatform::Windows => {
            let mut cmd = Command::new("rundll32");
            cmd.arg("url.dll,FileProtocolHandler").arg(path);
            cmd
        }
    };
    command
        .env_remove(vanora_core::runtime::OSC7577_TOKEN_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|error| format!("Could not open file: {error}"))
}

fn launch_url(url: &str) -> Result<(), String> {
    if let Some(program) = browser_command_from_env(env::var_os("BROWSER").as_deref())
        && Command::new(program)
            .env_remove(vanora_core::runtime::OSC7577_TOKEN_ENV)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    {
        return Ok(());
    }
    let platform =
        current_platform().ok_or("Opening links on Android requires Termux or BROWSER")?;
    let command = open_command(platform, url);
    Command::new(command.program)
        .env_remove(vanora_core::runtime::OSC7577_TOKEN_ENV)
        .args(&command.args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
        .map_err(|error| format!("Could not open link: {error}"))
}

#[cfg(test)]
mod tests {
    use ratatui::text::Span;

    use super::*;

    const LINK: &str = "\x1b]8;;https://example.com\x1b\\click\x1b]8;;\x1b\\";

    fn line(text: &str) -> Line<'static> {
        Line::from(vec![Span::raw(text.to_owned())])
    }

    fn hits_of(text: &str, width: u16) -> Vec<HyperlinkHit> {
        let mut hits = Vec::new();
        line_hyperlink_hits(&line(text), 3, width, &mut hits);
        hits
    }

    #[test]
    fn a_link_records_the_columns_its_label_covers() {
        assert_eq!(
            hits_of(LINK, 80),
            [HyperlinkHit {
                row: 3,
                start_col: 0,
                end_col: 4,
                url: "https://example.com".to_owned(),
            }]
        );
    }

    #[test]
    fn a_press_hits_only_the_link_columns_on_its_own_row() {
        let hit = HyperlinkHit {
            row: 3,
            start_col: 2,
            end_col: 6,
            url: "https://example.com".to_owned(),
        };
        let hits = [hit];

        assert_eq!(
            hit_at(&hits, 3, 2).map(|hit| hit.url.as_str()),
            Some("https://example.com")
        );
        assert_eq!(
            hit_at(&hits, 3, 6).map(|hit| hit.url.as_str()),
            Some("https://example.com")
        );
        assert!(hit_at(&hits, 3, 1).is_none());
        assert!(hit_at(&hits, 3, 7).is_none());
        assert!(hit_at(&hits, 4, 4).is_none());
    }

    #[test]
    fn web_mail_and_safe_local_file_urls_are_openable() {
        for url in [
            "https://example.com",
            "HTTP://EXAMPLE.COM/path",
            "mailto:person@example.com",
            "MailTo:person@example.com",
        ] {
            assert_eq!(openable_url(url), Some(url), "{url} opens");
            assert_eq!(classify_open_target(url), Some(OpenTarget::External(url)));
        }

        assert_eq!(
            classify_open_target("file:///tmp/my%20notes.md#L10-L20"),
            Some(OpenTarget::LocalFile(PathBuf::from("/tmp/my notes.md")))
        );
        assert_eq!(
            classify_open_target("file://localhost/tmp/readme.md?raw=1"),
            Some(OpenTarget::LocalFile(PathBuf::from("/tmp/readme.md")))
        );

        for url in [
            "",
            "example.com",
            "ftp://example.com",
            "file://evil.com/tmp/secret",
            "file:////evil.com/share/secret",
            "file:///\\\\evil.com\\share\\secret",
            "javascript:alert(1)",
            "https://",
            "https:/one-slash",
            "mailto:",
            "https://example.com/\x1b]0;title\x07",
        ] {
            assert_eq!(openable_url(url), None, "{url:?} is ignored");
        }
    }

    #[test]
    fn each_platform_hands_the_url_to_its_system_opener() {
        assert_eq!(
            open_command(OpenPlatform::Linux, "https://example.com"),
            OpenCommand {
                program: "xdg-open",
                args: vec!["https://example.com"],
            }
        );
        assert_eq!(
            open_command(OpenPlatform::Termux, "https://example.com"),
            OpenCommand {
                program: "termux-open-url",
                args: vec!["https://example.com"],
            }
        );
        assert_eq!(
            open_command(OpenPlatform::MacOs, "https://example.com"),
            OpenCommand {
                program: "open",
                args: vec!["https://example.com"],
            }
        );
        assert_eq!(
            open_command(OpenPlatform::Windows, "https://example.com/?a=1&b=2"),
            OpenCommand {
                program: "rundll32",
                args: vec![
                    "url.dll,FileProtocolHandler",
                    "https://example.com/?a=1&b=2"
                ],
            }
        );
    }

    #[test]
    fn local_browser_and_shift_click_detection_follow_the_terminal_environment() {
        fn lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
            move |name: &str| {
                vars.iter()
                    .find_map(|(key, value)| (*key == name).then(|| OsString::from(value)))
            }
        }

        let linux = Some(OpenPlatform::Linux);
        assert!(can_open_browser_with_env(
            lookup(&[]),
            Some(OpenPlatform::Termux)
        ));
        assert!(!can_open_browser_with_env(lookup(&[]), None));
        assert!(!can_open_browser_with_env(
            lookup(&[("SSH_CONNECTION", "1 2 3 4"), ("DISPLAY", ":0")]),
            linux
        ));
        assert!(can_open_browser_with_env(
            lookup(&[
                ("SSH_CONNECTION", "1 2 3 4"),
                (
                    "BROWSER",
                    "/usr/lib/code-server/lib/vscode/bin/helpers/browser.sh"
                ),
            ]),
            linux
        ));
        assert!(can_open_browser_with_env(
            lookup(&[
                ("SSH_CONNECTION", "1 2 3 4"),
                ("VSCODE_IPC_HOOK_CLI", "/tmp/vscode-ipc.sock"),
            ]),
            linux
        ));
        assert!(!can_open_browser_with_env(
            lookup(&[
                ("WEZTERM_UNIX_SOCKET", "/run/user/1000/wezterm/sock"),
                ("DISPLAY", ":0"),
            ]),
            linux
        ));
        assert!(can_open_browser_with_env(
            lookup(&[
                ("WEZTERM_UNIX_SOCKET", "/run/user/1000/wezterm/gui-sock-123"),
                ("DISPLAY", ":0"),
            ]),
            linux
        ));
        assert!(!can_open_browser_with_env(lookup(&[]), linux));
        assert!(can_open_browser_with_env(
            lookup(&[("WSL_DISTRO_NAME", "Ubuntu")]),
            linux
        ));

        assert!(uses_shift_click_with_env(
            lookup(&[("TERM_PROGRAM", "WezTerm"), ("DISPLAY", ":0")]),
            linux
        ));
        assert!(uses_shift_click_with_env(
            lookup(&[("SSH_TTY", "/dev/pts/0")]),
            linux
        ));
        assert!(!uses_shift_click_with_env(
            lookup(&[
                ("TERM_PROGRAM", "vscode"),
                ("VSCODE_IPC_HOOK_CLI", "/tmp/vscode-ipc.sock"),
            ]),
            linux
        ));
    }
}
