//! Clickable OSC 8 transcript links: the painted labels a press hits, the schemes a click opens,
//! and the platform command that hands the URL to the system browser.

use std::{
    env,
    ffi::{OsStr, OsString},
    path::Path,
    process::{Command, Stdio},
};

use ratatui::text::Line;
use unicode_segmentation::UnicodeSegmentation;

use crate::tui::{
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
                            push_hit(hits, row, start, column, width, url);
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

/// Pushes the hit for a label that covers the columns `start..end`, or drops it when it is empty,
/// starts past the row, or leaves the recorded hits full.
fn push_hit(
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

/// The URL a press may open, or `None` for every other scheme.
///
/// Only `http`, `https` and `mailto` targets open; the check is case-insensitive and shares the
/// renderer's rule, so every painted link is openable.
pub(crate) fn openable_url(url: &str) -> Option<&str> {
    terminal_hyperlink_target(url)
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

fn current_platform() -> OpenPlatform {
    if cfg!(target_os = "macos") {
        OpenPlatform::MacOs
    } else if cfg!(target_os = "windows") {
        OpenPlatform::Windows
    } else {
        OpenPlatform::Linux
    }
}

/// Opens `url` in the system browser without waiting for it.
///
/// A URL whose scheme is not `http`, `https` or `mailto` is ignored, and the error is the status
/// to report when the opener could not be started; the opened browser's own exit is not observed.
pub(crate) fn open_url(url: &str) -> Result<(), String> {
    let Some(url) = openable_url(url) else {
        return Ok(());
    };
    launch_url(url)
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
    can_open_browser_with_env(|name| env::var_os(name), cfg!(target_os = "linux"))
}

fn can_open_browser_with_env(read_env: impl Fn(&str) -> Option<OsString>, is_linux: bool) -> bool {
    let has_non_empty = |name: &str| read_env(name).is_some_and(|value| !value.is_empty());
    if browser_command_from_env(read_env("BROWSER").as_deref()).is_some()
        || has_non_empty("VSCODE_IPC_HOOK_CLI")
    {
        return true;
    }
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
    if is_linux {
        let has_local_display = [
            "DISPLAY",
            "WAYLAND_DISPLAY",
            "TERMUX_VERSION",
            "WSL_DISTRO_NAME",
            "WSL_INTEROP",
        ]
        .into_iter()
        .any(has_non_empty);
        if !has_local_display {
            return false;
        }
    }
    true
}

/// Whether opening an OSC 8 link directly from the terminal requires holding
/// `Shift` to bypass TUI mouse capture: WezTerm intercepts bare `Ctrl+click` /
/// `Cmd+click` while mouse reporting is active (`BypassMouseReportingModifiers`
/// defaults to `SHIFT`), and over remote SSH without a browser bridge only the
/// outer terminal can open links locally.
pub(crate) fn uses_shift_click_to_open() -> bool {
    uses_shift_click_with_env(|name| env::var_os(name), cfg!(target_os = "linux"))
}

fn uses_shift_click_with_env(read_env: impl Fn(&str) -> Option<OsString>, is_linux: bool) -> bool {
    let is_wezterm = read_env("TERM_PROGRAM")
        .and_then(|value| value.into_string().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("WezTerm"))
        || read_env("WEZTERM_EXECUTABLE").is_some_and(|value| !value.is_empty())
        || read_env("WEZTERM_UNIX_SOCKET").is_some_and(|value| !value.is_empty());
    is_wezterm || !can_open_browser_with_env(&read_env, is_linux)
}

fn launch_url(url: &str) -> Result<(), String> {
    if let Some(program) = browser_command_from_env(env::var_os("BROWSER").as_deref())
        && Command::new(program)
            .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .is_ok()
    {
        return Ok(());
    }
    let command = open_command(current_platform(), url);
    Command::new(command.program)
        .env_remove(crate::runtime::OSC7577_TOKEN_ENV)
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
    fn styling_inside_the_label_takes_no_column() {
        let styled = "\x1b]8;;https://a.example\x1b\\\x1b[1;4mbo\x1b[0mld\x1b]8;;\x1b\\";

        assert_eq!(
            hits_of(styled, 80),
            [HyperlinkHit {
                row: 3,
                start_col: 0,
                end_col: 3,
                url: "https://a.example".to_owned(),
            }]
        );
    }

    #[test]
    fn several_links_keep_their_own_columns_and_urls() {
        let row = format!("go {LINK} and \x1b]8;;mailto:a@b.c\x07mail\x1b]8;;\x07");
        let hits = hits_of(&row, 80);

        assert_eq!(
            hits,
            [
                HyperlinkHit {
                    row: 3,
                    start_col: 3,
                    end_col: 7,
                    url: "https://example.com".to_owned(),
                },
                HyperlinkHit {
                    row: 3,
                    start_col: 13,
                    end_col: 16,
                    url: "mailto:a@b.c".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn a_wide_label_ends_after_its_wide_columns() {
        let wide = "\x1b]8;;https://a.example\x1b\\日本\x1b]8;;\x1b\\";

        assert_eq!(
            hits_of(wide, 80),
            [HyperlinkHit {
                row: 3,
                start_col: 0,
                end_col: 3,
                url: "https://a.example".to_owned(),
            }]
        );
    }

    #[test]
    fn a_link_without_a_closing_sequence_is_not_a_hit() {
        assert!(hits_of("\x1b]8;;https://example.com\x1b\\click", 80).is_empty());
    }

    #[test]
    fn an_empty_url_is_not_a_hit() {
        assert!(hits_of("\x1b]8;;\x1b\\click\x1b]8;;\x1b\\", 80).is_empty());
    }

    #[test]
    fn a_label_past_the_row_width_is_clipped_to_the_visible_columns() {
        let clipped = hits_of(&format!("  {LINK}"), 6);
        assert_eq!(clipped.len(), 1);
        assert_eq!(
            (clipped[0].start_col, clipped[0].end_col),
            (2, 5),
            "the label starts inside the row and stops at its last column"
        );

        assert!(
            hits_of(
                "      \x1b]8;;https://example.com\x1b\\click\x1b]8;;\x1b\\",
                6
            )
            .is_empty(),
            "a label that starts past the row is invisible"
        );
    }

    #[test]
    fn a_frame_records_at_most_the_hit_limit() {
        let mut row = String::from("l");
        for _ in 0..MAX_HYPERLINK_HITS + 3 {
            row.push_str("\x1b]8;;https://example.com\x1b\\l\x1b]8;;\x1b\\");
        }

        assert_eq!(hits_of(&row, u16::MAX).len(), MAX_HYPERLINK_HITS);
    }

    #[test]
    fn an_over_long_url_is_not_a_hit() {
        let url = format!("https://example.com/{}", "x".repeat(MAX_HYPERLINK_URL_LEN));
        let row = format!("\x1b]8;;{url}\x1b\\click\x1b]8;;\x1b\\");

        assert!(hits_of(&row, 80).is_empty());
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
    fn only_web_and_mail_schemes_are_openable() {
        for url in [
            "https://example.com",
            "HTTP://EXAMPLE.COM/path",
            "mailto:person@example.com",
            "MailTo:person@example.com",
        ] {
            assert_eq!(openable_url(url), Some(url), "{url} opens");
        }

        for url in [
            "",
            "example.com",
            "ftp://example.com",
            "file:///tmp/secret",
            "javascript:alert(1)",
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
    fn browser_env_accepts_single_executable_and_rejects_shell_arguments() {
        assert_eq!(
            browser_command_from_env(Some(OsStr::new(
                "/usr/lib/code-server/lib/vscode/bin/helpers/browser.sh"
            )))
            .as_deref(),
            Some(OsStr::new(
                "/usr/lib/code-server/lib/vscode/bin/helpers/browser.sh"
            ))
        );
        for rejected in ["", "  ", "firefox --new-window", "open\nurl"] {
            assert_eq!(browser_command_from_env(Some(OsStr::new(rejected))), None);
        }
    }

    #[test]
    fn local_browser_and_shift_click_detection_follow_the_terminal_environment() {
        fn lookup<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
            move |name: &str| {
                vars.iter()
                    .find_map(|(key, value)| (*key == name).then(|| OsString::from(value)))
            }
        }

        assert!(!can_open_browser_with_env(
            lookup(&[("SSH_CONNECTION", "1 2 3 4"), ("DISPLAY", ":0")]),
            true
        ));
        assert!(can_open_browser_with_env(
            lookup(&[
                ("SSH_CONNECTION", "1 2 3 4"),
                (
                    "BROWSER",
                    "/usr/lib/code-server/lib/vscode/bin/helpers/browser.sh"
                ),
            ]),
            true
        ));
        assert!(can_open_browser_with_env(
            lookup(&[
                ("SSH_CONNECTION", "1 2 3 4"),
                ("VSCODE_IPC_HOOK_CLI", "/tmp/vscode-ipc.sock"),
            ]),
            true
        ));
        assert!(!can_open_browser_with_env(
            lookup(&[
                ("WEZTERM_UNIX_SOCKET", "/run/user/1000/wezterm/sock"),
                ("DISPLAY", ":0"),
            ]),
            true
        ));
        assert!(can_open_browser_with_env(
            lookup(&[
                ("WEZTERM_UNIX_SOCKET", "/run/user/1000/wezterm/gui-sock-123"),
                ("DISPLAY", ":0"),
            ]),
            true
        ));
        assert!(!can_open_browser_with_env(lookup(&[]), true));
        assert!(can_open_browser_with_env(
            lookup(&[("WSL_DISTRO_NAME", "Ubuntu")]),
            true
        ));

        assert!(uses_shift_click_with_env(
            lookup(&[("TERM_PROGRAM", "WezTerm"), ("DISPLAY", ":0")]),
            true
        ));
        assert!(uses_shift_click_with_env(
            lookup(&[("SSH_TTY", "/dev/pts/0")]),
            true
        ));
        assert!(!uses_shift_click_with_env(
            lookup(&[
                ("TERM_PROGRAM", "vscode"),
                ("VSCODE_IPC_HOOK_CLI", "/tmp/vscode-ipc.sock"),
            ]),
            true
        ));
    }
}
