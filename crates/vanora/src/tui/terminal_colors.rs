//! Startup query for the terminal's colors and keyboard support.
//!
//! The `system` theme takes its hues from the terminal's ANSI palette and its
//! light/dark appearance from the terminal background. Terminals report both
//! through OSC color replies, so this module asks before the TUI enters the
//! alternate screen and before crossterm starts reading events:
//!
//! - `OSC 11 ; ?` for the default background,
//! - `OSC 4 ; N ; ?` for ANSI colors 0 through 15,
//! - `CSI ? u` for Kitty keyboard support,
//! - `CSI c` (DA1) as a sentinel for terminals that reply in request order.
//!
//! Reads are byte-level and short-lived. Anything that is not a terminal reply
//! is cached for the TUI input loop, so a key pressed while the query runs is
//! not lost. A timed-out or unsupported terminal reports no palette, which
//! keeps the existing `COLORFGBG`/ANSI-index fallback in the theme module.

// Only Unix sends the query, but the reply parser stays compiled everywhere so
// its tests run on Windows too.
#![cfg_attr(not(unix), allow(dead_code))]

use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use crate::tui::theme::TerminalPalette;
use vanora_tui_sdk::terminal_io::KeyboardSupport;

const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const PALETTE_SIZE: usize = 16;
const QUERY_TIMEOUT: Duration = Duration::from_millis(150);

/// Raw bytes read while waiting for replies that were not replies. The TUI
/// drains them before its first crossterm event poll.
static PENDING_INPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// Query the palette and keyboard capabilities with a shared deadline.
///
/// Must run before the alternate screen and crossterm's event reader are set
/// up. The reply bytes are consumed from stdin, so the function restores raw
/// mode before returning.
pub(crate) fn query() -> (Option<TerminalPalette>, KeyboardSupport) {
    #[cfg(unix)]
    {
        let (palette, keyboard, pending) = platform::query();
        if !pending.is_empty() {
            PENDING_INPUT
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(&pending);
        }
        let palette = match palette {
            Some(palette) => {
                // Keep the last answered palette for the next launch. A terminal that answers
                // once and then misses the query must not fall back to ANSI indices and repaint
                // the whole UI in a different palette.
                save_palette(palette);
                Some(palette)
            }
            None => load_palette(),
        };
        (palette, keyboard)
    }
    #[cfg(not(unix))]
    {
        (load_palette(), KeyboardSupport::Unknown)
    }
}

/// The cached terminal palette, beside the settings file. The cache is only a fallback: a
/// successful query always replaces it.
fn cache_path() -> Option<PathBuf> {
    crate::tui::user_config_dir()
        .ok()
        .map(|directory| directory.join("terminal-colors.json"))
}

fn save_palette(palette: TerminalPalette) {
    let Some(path) = cache_path() else {
        return;
    };
    let _ = save_palette_at(&path, &palette);
}

fn load_palette() -> Option<TerminalPalette> {
    load_palette_at(&cache_path()?)
}

fn save_palette_at(path: &Path, palette: &TerminalPalette) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, serde_json::to_vec(palette)?)
}

fn load_palette_at(path: &Path) -> Option<TerminalPalette> {
    let bytes = fs::read(path).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Take the input bytes that arrived while the palette query was running.
pub(crate) fn take_pending_input() -> Vec<u8> {
    std::mem::take(&mut *PENDING_INPUT.lock().unwrap_or_else(PoisonError::into_inner))
}

/// Which reported color an OSC reply carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ColorTarget {
    Background,
    Palette(u8),
}

/// Parse one complete OSC 4 or OSC 11 color reply.
///
/// OSC 10 (foreground) and every other OSC command are rejected: this query
/// only asks for the background and the 16-color palette.
fn parse_osc_color_reply(sequence: &[u8]) -> Option<(ColorTarget, (u8, u8, u8))> {
    let body = sequence.strip_prefix(b"\x1b]")?;
    let body = body
        .strip_suffix(&[BEL])
        .or_else(|| body.strip_suffix(b"\x1b\\"))?;
    let separator = body.iter().position(|byte| *byte == b';')?;
    let target = &body[..separator];
    let rest = &body[separator + 1..];
    match target {
        b"11" => Some((ColorTarget::Background, parse_osc_color_value(rest)?)),
        b"4" => {
            let index_end = rest.iter().position(|byte| *byte == b';')?;
            let index = parse_palette_index(&rest[..index_end])?;
            Some((
                ColorTarget::Palette(index),
                parse_osc_color_value(&rest[index_end + 1..])?,
            ))
        }
        _ => None,
    }
}

fn parse_palette_index(value: &[u8]) -> Option<u8> {
    if value.is_empty() || !value.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let index = std::str::from_utf8(value).ok()?.parse::<u8>().ok()?;
    (usize::from(index) < PALETTE_SIZE).then_some(index)
}

/// Parse `rgb:rrrr/gggg/bbbb`, `#rrggbb`, or `#rgb`.
fn parse_osc_color_value(value: &[u8]) -> Option<(u8, u8, u8)> {
    let value = std::str::from_utf8(value).ok()?.trim();
    if let Some(hex) = value.strip_prefix('#') {
        if !hex.is_ascii() || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        return match hex.len() {
            3 => Some((
                parse_hex_channel(&hex[0..1])?,
                parse_hex_channel(&hex[1..2])?,
                parse_hex_channel(&hex[2..3])?,
            )),
            6 => Some((
                parse_hex_channel(&hex[0..2])?,
                parse_hex_channel(&hex[2..4])?,
                parse_hex_channel(&hex[4..6])?,
            )),
            _ => None,
        };
    }

    let rgb = strip_color_prefix(value, "rgb:").or_else(|| strip_color_prefix(value, "rgba:"))?;
    let mut channels = rgb.split('/');
    let (red, green, blue) = (channels.next()?, channels.next()?, channels.next()?);
    if channels.next().is_some() {
        return None;
    }
    Some((
        parse_hex_channel(red)?,
        parse_hex_channel(green)?,
        parse_hex_channel(blue)?,
    ))
}

fn strip_color_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .filter(|candidate| candidate.eq_ignore_ascii_case(prefix))
        .map(|_| &value[prefix.len()..])
}

/// An OSC channel is 1 to 4 hexadecimal digits, scaled to 0-255.
fn parse_hex_channel(channel: &str) -> Option<u8> {
    if channel.is_empty()
        || channel.len() > 4
        || !channel.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let value = u32::from_str_radix(channel, 16).ok()?;
    let maximum = 16u32.pow(u32::try_from(channel.len()).ok()?) - 1;
    Some(((f64::from(value) / f64::from(maximum)) * 255.0).round() as u8)
}

/// Whether a complete CSI sequence is a primary device attributes reply.
fn is_device_attributes_reply(sequence: &[u8]) -> bool {
    sequence
        .strip_prefix(b"\x1b[?")
        .and_then(|rest| rest.strip_suffix(b"c"))
        .is_some_and(|params| {
            params
                .iter()
                .all(|byte| byte.is_ascii_digit() || *byte == b';')
        })
}

/// The replies collected so far and the tail of the last read that is not a
/// complete sequence yet.
#[derive(Default)]
struct PaletteReplies {
    background: Option<(u8, u8, u8)>,
    colors: [Option<(u8, u8, u8)>; PALETTE_SIZE],
    received_da1: bool,
    received_keyboard: bool,
    scratch: Vec<u8>,
}

impl PaletteReplies {
    /// Feed one read. Complete replies are consumed and non-reply input is
    /// appended to `pending`.
    fn feed(&mut self, data: &[u8], pending: &mut Vec<u8>) {
        self.scratch.extend_from_slice(data);
        let mut index = 0;
        while index < self.scratch.len() {
            if self.scratch[index] != ESC {
                pending.push(self.scratch[index]);
                index += 1;
                continue;
            }
            if index + 1 >= self.scratch.len() {
                break;
            }
            match self.scratch[index + 1] {
                b']' => {
                    let Some(length) = osc_length(&self.scratch[index..]) else {
                        break;
                    };
                    let sequence = &self.scratch[index..index + length];
                    // Every complete OSC sequence is terminal output, not a
                    // keystroke. Only color replies change the palette.
                    if let Some((target, color)) = parse_osc_color_reply(sequence) {
                        match target {
                            ColorTarget::Background => self.background = Some(color),
                            ColorTarget::Palette(slot) => {
                                self.colors[usize::from(slot)] = Some(color);
                            }
                        }
                    }
                    index += length;
                }
                b'[' => {
                    let Some(length) = csi_length(&self.scratch[index..]) else {
                        break;
                    };
                    let sequence = &self.scratch[index..index + length];
                    if is_device_attributes_reply(sequence) {
                        self.received_da1 = true;
                    } else if sequence
                        .strip_prefix(b"\x1b[?")
                        .and_then(|body| body.strip_suffix(b"u"))
                        .is_some_and(|flags| {
                            !flags.is_empty() && flags.iter().all(u8::is_ascii_digit)
                        })
                    {
                        self.received_keyboard = true;
                    } else {
                        // Arrow keys and other user input must reach the TUI.
                        pending.extend_from_slice(sequence);
                    }
                    index += length;
                }
                _ => {
                    // Keep a bare/Alt escape for the input loop.
                    pending.push(ESC);
                    index += 1;
                }
            }
        }
        self.scratch.drain(..index);
    }

    /// Move an unfinished tail to `pending` and return the palette only if the
    /// terminal reported its background and all 16 ANSI colors.
    fn finish(&mut self, pending: &mut Vec<u8>) -> Option<TerminalPalette> {
        pending.extend_from_slice(&self.scratch);
        self.scratch.clear();
        self.palette()
    }

    fn palette(&self) -> Option<TerminalPalette> {
        let background = self.background?;
        let colors = self
            .colors
            .iter()
            .copied()
            .collect::<Option<Vec<_>>>()
            .and_then(|colors| colors.try_into().ok());
        Some(TerminalPalette { background, colors })
    }
}

fn osc_length(input: &[u8]) -> Option<usize> {
    let mut index = 2;
    while index < input.len() {
        if input[index] == BEL {
            return Some(index + 1);
        }
        if input[index] == ESC {
            if index + 1 >= input.len() {
                return None;
            }
            if input[index + 1] == b'\\' {
                return Some(index + 2);
            }
        }
        index += 1;
    }
    None
}

fn csi_length(input: &[u8]) -> Option<usize> {
    let mut index = 2;
    while index < input.len() {
        if (0x40..=0x7e).contains(&input[index]) {
            return Some(index + 1);
        }
        index += 1;
    }
    None
}

/// Read replies until DA1 or the total timeout.
///
/// `wait` and `read` are parameters so tests can script replies and timeouts
/// without a terminal.
fn read_replies<W, R>(
    timeout: Duration,
    mut wait: W,
    mut read: R,
) -> (Option<TerminalPalette>, KeyboardSupport, Vec<u8>)
where
    W: FnMut(Duration) -> bool,
    R: FnMut(&mut [u8]) -> io::Result<usize>,
{
    let mut replies = PaletteReplies::default();
    let mut pending = Vec::new();
    let deadline = Instant::now() + timeout;
    loop {
        if replies.received_da1 {
            break;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || !wait(remaining) {
            break;
        }
        let mut buffer = [0u8; 256];
        match read(&mut buffer) {
            Ok(0) => break,
            Ok(length) if length <= buffer.len() => {
                replies.feed(&buffer[..length], &mut pending);
            }
            Ok(_) => break,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let palette = replies.finish(&mut pending);
    let keyboard = if replies.received_keyboard {
        KeyboardSupport::Kitty
    } else if replies.received_da1 {
        KeyboardSupport::Legacy
    } else {
        KeyboardSupport::Unknown
    };
    (palette, keyboard, pending)
}

#[cfg(unix)]
mod platform {
    use std::{
        fs::File,
        io::{self, IsTerminal, Read, Write},
        os::{
            fd::{AsFd, AsRawFd},
            raw::{c_int, c_short},
        },
    };

    use crossterm::terminal;

    use super::{KeyboardSupport, PALETTE_SIZE, QUERY_TIMEOUT, TerminalPalette, read_replies};

    const POLLIN: c_short = 0x0001;

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    ))]
    type PollCount = u32;
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd",
        target_os = "openbsd",
        target_os = "netbsd",
        target_os = "dragonfly"
    )))]
    type PollCount = std::os::raw::c_ulong;

    #[repr(C)]
    struct PollFd {
        fd: c_int,
        events: c_short,
        revents: c_short,
    }

    // `nfds_t` is `unsigned long` on Linux and `unsigned int` on BSD/macOS.
    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: PollCount, timeout: c_int) -> c_int;
    }

    pub(super) fn query() -> (Option<TerminalPalette>, KeyboardSupport, Vec<u8>) {
        let unavailable = (None, KeyboardSupport::Unknown, Vec::new());
        let stdin = io::stdin();
        if !stdin.is_terminal() || !io::stdout().is_terminal() {
            return unavailable;
        }
        // Stdin's shared buffer can read ahead of the poll on the terminal descriptor.
        let Ok(mut input) = stdin.as_fd().try_clone_to_owned().map(File::from) else {
            return unavailable;
        };
        let already_raw = terminal::is_raw_mode_enabled().unwrap_or(false);
        if !already_raw && terminal::enable_raw_mode().is_err() {
            return unavailable;
        }
        let _raw_mode = RawModeGuard {
            restore: !already_raw,
        };
        let mut stdout = io::stdout();
        if write_query(&mut stdout).is_err() {
            return unavailable;
        }
        let fd = input.as_raw_fd();
        read_replies(
            QUERY_TIMEOUT,
            |timeout| wait_readable(fd, timeout),
            |buffer| input.read(buffer),
        )
    }

    struct RawModeGuard {
        restore: bool,
    }

    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            if self.restore {
                let _ = terminal::disable_raw_mode();
            }
        }
    }

    fn write_query(stdout: &mut impl Write) -> io::Result<()> {
        stdout.write_all(b"\x1b]11;?\x07")?;
        for index in 0..PALETTE_SIZE {
            write!(stdout, "\x1b]4;{index};?\x07")?;
        }
        stdout.write_all(b"\x1b[?u\x1b[c")?;
        stdout.flush()
    }

    fn wait_readable(fd: c_int, timeout: std::time::Duration) -> bool {
        let millis = timeout.as_millis().min(c_int::MAX as u128) as c_int;
        let mut descriptor = PollFd {
            fd,
            events: POLLIN,
            revents: 0,
        };
        // SAFETY: `descriptor` is a valid pollfd for exactly one descriptor and
        // the function only writes `revents` into it.
        unsafe { poll(&mut descriptor, 1, millis) > 0 }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reply(value: &str) -> Vec<u8> {
        format!("\x1b]11;{value}\x07").into_bytes()
    }

    fn complete_replies() -> Vec<u8> {
        let mut bytes = reply("rgb:1e1e/1e1e/2e2e");
        for index in 0..PALETTE_SIZE {
            bytes.extend(format!("\x1b]4;{index};#0a0b0c\x07").bytes());
        }
        bytes.extend_from_slice(b"\x1b[?1;2c");
        bytes
    }

    fn read_chunks(chunks: &[&[u8]]) -> (Option<TerminalPalette>, KeyboardSupport, Vec<u8>) {
        let mut chunks = chunks.iter();
        read_replies(
            Duration::from_secs(1),
            |_| true,
            |buffer| match chunks.next() {
                Some(chunk) => {
                    assert!(chunk.len() <= buffer.len());
                    buffer[..chunk.len()].copy_from_slice(chunk);
                    Ok(chunk.len())
                }
                None => Ok(0),
            },
        )
    }

    #[test]
    fn the_last_palette_round_trips_through_the_cache() {
        let directory =
            std::env::temp_dir().join(format!("vanora-terminal-colors-{}", std::process::id()));
        let path = directory.join("terminal-colors.json");
        let palette = TerminalPalette {
            background: (0x1e, 0x1e, 0x2e),
            colors: Some([(0x0a, 0x0b, 0x0c); 16]),
        };
        save_palette_at(&path, &palette).unwrap();
        assert_eq!(load_palette_at(&path), Some(palette));

        let background_only = TerminalPalette {
            background: (0xef, 0xf1, 0xf5),
            colors: None,
        };
        save_palette_at(&path, &background_only).unwrap();
        assert_eq!(load_palette_at(&path), Some(background_only));
        fs::write(&path, b"{not json").unwrap();
        assert_eq!(load_palette_at(&path), None);
        let _ = fs::remove_dir_all(directory);
    }

    #[test]
    fn parses_rgb_and_hex_osc_values() {
        assert_eq!(
            parse_osc_color_value(b"rgb:1e1e/1e1e/2e2e"),
            Some((0x1e, 0x1e, 0x2e))
        );
        assert_eq!(
            parse_osc_color_value(b"rgb:ff/00/80"),
            Some((0xff, 0x00, 0x80))
        );
        assert_eq!(parse_osc_color_value(b"#102030"), Some((0x10, 0x20, 0x30)));
        assert_eq!(parse_osc_color_value(b"#abc"), Some((0xaa, 0xbb, 0xcc)));
        assert_eq!(
            parse_osc_color_value(b"RGBA:0/0/0"),
            Some((0x00, 0x00, 0x00))
        );
    }

    #[test]
    fn rejects_invalid_or_truncated_osc_values() {
        for value in [
            b"".as_slice(),
            b"#",
            b"#12",
            b"#1234",
            b"#1234567",
            b"rgb:12/34",
            b"rgb:12/34/56/78",
            b"rgb:gg/00/00",
            b"rgb:10000/0/0",
            b"rgb:/00/00",
            b"not-a-color",
        ] {
            assert_eq!(parse_osc_color_value(value), None, "value {value:?}");
        }
    }

    #[test]
    fn parses_only_background_and_palette_osc_replies() {
        assert_eq!(
            parse_osc_color_reply(b"\x1b]11;rgb:0000/1111/2222\x07"),
            Some((ColorTarget::Background, (0x00, 0x11, 0x22)))
        );
        assert_eq!(
            parse_osc_color_reply(b"\x1b]4;15;rgb:ffff/ffff/ffff\x1b\\"),
            Some((ColorTarget::Palette(15), (0xff, 0xff, 0xff)))
        );
        assert_eq!(
            parse_osc_color_reply(b"\x1b]4;0;#123456\x07"),
            Some((ColorTarget::Palette(0), (0x12, 0x34, 0x56)))
        );
        for sequence in [
            b"\x1b]10;rgb:ffff/ffff/ffff\x07".as_slice(),
            b"\x1b]4;16;rgb:ffff/ffff/ffff\x07",
            b"\x1b]4;1;rgb:ffff/ffff/ffff",
            b"\x1b]11;rgb:ffff/ffff/ffff",
            b"\x1b[?1;2c",
            b"plain key",
        ] {
            assert_eq!(
                parse_osc_color_reply(sequence),
                None,
                "sequence {sequence:?}"
            );
        }
    }

    #[test]
    fn assembles_a_palette_from_chunked_replies() {
        let bytes = complete_replies();
        let chunks = bytes.chunks(7).collect::<Vec<_>>();
        let (palette, _, pending) = read_chunks(&chunks);
        let palette = palette.expect("complete replies assemble a palette");
        assert_eq!(palette.background, (0x1e, 0x1e, 0x2e));
        assert_eq!(palette.colors, Some([(0x0a, 0x0b, 0x0c); 16]));
        assert!(pending.is_empty(), "replies must not leak into input");
    }

    #[test]
    fn consumes_a_device_reply_delivered_after_all_palette_colors() {
        let bytes = complete_replies();
        let colors = bytes.strip_suffix(b"\x1b[?1;2c").unwrap();
        let mut chunks = colors.chunks(128).collect::<Vec<_>>();
        chunks.push(b"\x1b[?1;2cz");
        let (palette, _, pending) = read_chunks(&chunks);
        assert!(palette.unwrap().colors.is_some());
        assert_eq!(pending, b"z");
    }

    #[test]
    fn a_background_without_the_full_palette_still_builds_the_system_theme() {
        let bytes = complete_replies();
        // Drop ANSI color 15.
        let without_last = &bytes[..bytes.len() - "\x1b]4;15;#0a0b0c\x07\x1b[?1;2c".len()];
        let (palette, _, _) = read_chunks(&[without_last, b"\x1b[?1;2c"]);
        let palette = palette.expect("the background alone is enough");
        assert_eq!(palette.background, (0x1e, 0x1e, 0x2e));
        assert_eq!(palette.colors, None);
    }

    #[test]
    fn keeps_non_reply_input_for_the_tui() {
        let mut bytes = b"a".to_vec();
        bytes.extend(reply("rgb:1010/2020/3030"));
        bytes.extend_from_slice(b"\x1b[A");
        bytes.extend_from_slice(b"\x1b]4;0;rgb:0000/0000/0000\x07");
        bytes.extend_from_slice(b"\x1b[?1;2c");
        bytes.push(b'z');
        let (_, keyboard, pending) = read_chunks(&[&bytes]);
        assert_eq!(keyboard, KeyboardSupport::Legacy);
        assert_eq!(pending, b"a\x1b[Az");
    }

    #[test]
    fn kitty_reply_is_consumed_without_eating_input() {
        let (_, keyboard, pending) = read_chunks(&[b"a\x1b[?", b"0u\x1b[97u\x1b[?1;2c"]);
        assert_eq!(keyboard, KeyboardSupport::Kitty);
        assert_eq!(pending, b"a\x1b[97u");
    }

    #[test]
    fn timeout_without_replies_returns_none() {
        let mut waited = 0;
        let (palette, keyboard, pending) = read_replies(
            Duration::from_millis(1),
            |_| {
                waited += 1;
                false
            },
            |_| panic!("read must not run when the wait times out"),
        );
        assert_eq!(waited, 1);
        assert_eq!(palette, None);
        assert_eq!(keyboard, KeyboardSupport::Unknown);
        assert!(pending.is_empty());
    }

    #[test]
    fn truncated_reply_at_timeout_is_cached_as_input() {
        let partial = b"\x1b]11;rgb:1e1e/1e1e/2e2e";
        let (palette, _, pending) = read_chunks(&[partial]);
        assert_eq!(palette, None);
        assert_eq!(pending, partial);
    }

    #[test]
    fn device_attributes_reply_is_the_end_sentinel() {
        let mut replies = PaletteReplies::default();
        let mut pending = Vec::new();
        replies.feed(b"\x1b[?1;2c", &mut pending);
        assert!(replies.received_da1);
        assert!(pending.is_empty());
        assert_eq!(
            parse_osc_color_reply(b"\x1b[?1;2c"),
            None,
            "DA1 is not a color reply"
        );
    }
}
