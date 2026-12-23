//! Startup query for the terminal's colors, keyboard, and image support.
//!
//! The `system` theme takes its hues from the terminal's ANSI palette and its
//! light/dark appearance from the terminal background. Terminals report both
//! through OSC color replies, so this module asks before the TUI enters the
//! alternate screen and before crossterm starts reading events:
//!
//! - `OSC 11 ; ?` for the default background,
//! - `OSC 4 ; N ; ?` for ANSI colors 0 through 15,
//! - `CSI ? u` for Kitty keyboard support,
//! - `CSI 16 t` for the cell pixel size Sixel sizes its images with,
//! - `CSI c` (DA1) as a sentinel for terminals that reply in request order; its
//!   attribute `4` reports Sixel graphics support.
//!
//! Reads are byte-level and short-lived. Anything that is not a terminal reply
//! is cached for the TUI input loop, so a key pressed while the query runs is
//! not lost. A timed-out or unsupported terminal reports no palette, which
//! keeps the existing `COLORFGBG`/ANSI-index fallback in the theme module.

// Only Unix and Windows send the query, but the reply parser stays compiled everywhere so
// its tests run on every platform too.
#![cfg_attr(not(any(unix, windows)), allow(dead_code))]

#[cfg(any(unix, test))]
use std::{io, time::Instant};
use std::{
    sync::{Mutex, PoisonError},
    time::Duration,
};

use crate::{
    image_protocol::{TerminalImageSupport, record_terminal_support},
    theme::TerminalPalette,
};
use vanora_tui_sdk::terminal_io::KeyboardSupport;

#[cfg(any(unix, test))]
const ESC: u8 = 0x1b;
const BEL: u8 = 0x07;
const PALETTE_SIZE: usize = 16;
const QUERY_TIMEOUT: Duration = Duration::from_millis(150);

/// Raw bytes read while waiting for replies that were not replies. The TUI
/// drains them before its first crossterm event poll.
static PENDING_INPUT: Mutex<Vec<u8>> = Mutex::new(Vec::new());

/// Restores raw mode when the query finishes, unless the caller had already set it.
struct RawModeGuard {
    restore: bool,
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        if self.restore {
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
}

/// Query the palette, keyboard, and image capabilities with a shared deadline.
///
/// Must run before the alternate screen and crossterm's event reader are set
/// up. The reply bytes are consumed from stdin, so the function restores raw
/// mode before returning.
pub(crate) fn query() -> (Option<TerminalPalette>, KeyboardSupport) {
    #[cfg(any(unix, windows))]
    {
        let (palette, keyboard, pending, support) = platform::query();
        record_terminal_support(support);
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
    #[cfg(not(any(unix, windows)))]
    {
        (load_palette(), KeyboardSupport::Unknown)
    }
}

/// The cached terminal palette, beside the settings file. The cache is only a fallback: a
/// successful query always replaces it.
fn save_palette(palette: TerminalPalette) {
    if let (Ok(directory), Ok(payload)) =
        (crate::user_config_dir(), serde_json::to_string(&palette))
    {
        let _ = vanora_core::runtime::storage::save_terminal_palette(&directory, &payload);
    }
}

fn load_palette() -> Option<TerminalPalette> {
    let directory = crate::user_config_dir().ok()?;
    let payload = vanora_core::runtime::storage::load_terminal_palette(&directory).ok()??;
    serde_json::from_str(&payload).ok()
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

/// Whether a primary device attributes reply advertises Sixel graphics (attribute 4).
fn da1_reports_sixel(sequence: &[u8]) -> bool {
    sequence
        .strip_prefix(b"\x1b[?")
        .and_then(|rest| rest.strip_suffix(b"c"))
        .is_some_and(|params| {
            params
                .split(|byte| *byte == b';')
                .any(|param| param == b"4")
        })
}

/// The cell pixel size `(width, height)` from an XTWINOPS `CSI 6 ; height ; width t` reply.
fn parse_cell_size_reply(sequence: &[u8]) -> Option<(u16, u16)> {
    let params = sequence.strip_prefix(b"\x1b[")?.strip_suffix(b"t")?;
    let mut parts = params.split(|byte| *byte == b';');
    if parts.next()? != b"6" {
        return None;
    }
    let height = std::str::from_utf8(parts.next()?)
        .ok()?
        .parse::<u16>()
        .ok()?;
    let width = std::str::from_utf8(parts.next()?)
        .ok()?
        .parse::<u16>()
        .ok()?;
    if parts.next().is_some() || width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

/// The replies collected so far and the tail of the last read that is not a
/// complete sequence yet.
#[derive(Default)]
#[cfg(any(unix, test))]
struct PaletteReplies {
    background: Option<(u8, u8, u8)>,
    colors: [Option<(u8, u8, u8)>; PALETTE_SIZE],
    received_da1: bool,
    received_keyboard: bool,
    sixel: bool,
    cell_pixels: Option<(u16, u16)>,
    scratch: Vec<u8>,
}

#[cfg(any(unix, test))]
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
                        if da1_reports_sixel(sequence) {
                            self.sixel = true;
                        }
                    } else if let Some(cell_pixels) = parse_cell_size_reply(sequence) {
                        self.cell_pixels = Some(cell_pixels);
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
        assemble_palette(self.background, &self.colors)
    }
}

/// The palette a terminal reported: nothing without its background, and its ANSI colors only when
/// it reported all of them.
fn assemble_palette(
    background: Option<(u8, u8, u8)>,
    colors: &[Option<(u8, u8, u8)>; PALETTE_SIZE],
) -> Option<TerminalPalette> {
    Some(TerminalPalette {
        background: background?,
        colors: colors
            .iter()
            .copied()
            .collect::<Option<Vec<_>>>()
            .and_then(|colors| colors.try_into().ok()),
    })
}

#[cfg(any(unix, test))]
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

#[cfg(any(unix, test))]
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
#[cfg(any(unix, test))]
fn read_replies<W, R>(
    timeout: Duration,
    mut wait: W,
    mut read: R,
) -> (
    Option<TerminalPalette>,
    KeyboardSupport,
    Vec<u8>,
    TerminalImageSupport,
)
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
    let support = TerminalImageSupport {
        sixel: replies.sixel,
        cell_pixels: replies.cell_pixels,
    };
    (palette, keyboard, pending, support)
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

    use super::{
        KeyboardSupport, PALETTE_SIZE, QUERY_TIMEOUT, RawModeGuard, TerminalImageSupport,
        TerminalPalette, read_replies,
    };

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

    pub(super) fn query() -> (
        Option<TerminalPalette>,
        KeyboardSupport,
        Vec<u8>,
        TerminalImageSupport,
    ) {
        let unavailable = (
            None,
            KeyboardSupport::Unknown,
            Vec::new(),
            TerminalImageSupport::default(),
        );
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

    fn write_query(stdout: &mut impl Write) -> io::Result<()> {
        stdout.write_all(b"\x1b]11;?\x07")?;
        for index in 0..PALETTE_SIZE {
            write!(stdout, "\x1b]4;{index};?\x07")?;
        }
        // The cell size reply precedes the DA1 sentinel so the read stops after both.
        stdout.write_all(b"\x1b[?u\x1b[16t\x1b[c")?;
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

/// Windows queries the console through crossterm's key events.
///
/// The replies arrive as key records, and crossterm drops the control characters among them. So
/// the characters that remain (`[?61;4;...c`, `[6;20;10t`, `]11;rgb:0c0c/0c0c/0c0c\`) are
/// reassembled and parsed by their bodies. Keys typed while the query runs are kept for the TUI
/// input loop.
#[cfg(windows)]
mod platform {
    use std::{
        io::{self, IsTerminal, Write},
        time::{Duration, Instant},
    };

    use crossterm::{
        event::{self, Event, KeyCode, KeyEventKind},
        terminal,
    };

    use super::{
        ColorTarget, KeyboardSupport, PALETTE_SIZE, QUERY_TIMEOUT, RawModeGuard,
        TerminalImageSupport, TerminalPalette, assemble_palette, da1_reports_sixel,
        is_device_attributes_reply, parse_cell_size_reply, parse_osc_color_reply,
    };

    /// How long colors may follow the device attributes. The console answers those itself, while
    /// an older one passes a question about colors on to the terminal it runs in.
    const COLOR_GRACE: Duration = Duration::from_millis(50);

    pub(super) fn query() -> (
        Option<TerminalPalette>,
        KeyboardSupport,
        Vec<u8>,
        TerminalImageSupport,
    ) {
        let unavailable = (
            None,
            KeyboardSupport::Unknown,
            Vec::new(),
            TerminalImageSupport::default(),
        );
        if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
            return unavailable;
        }
        // The classic console prints escape sequences as text until this turns them on.
        if !crossterm::ansi_support::supports_ansi() {
            return unavailable;
        }
        let already_raw = terminal::is_raw_mode_enabled().unwrap_or(false);
        if !already_raw && terminal::enable_raw_mode().is_err() {
            return unavailable;
        }
        let _raw_mode = RawModeGuard {
            restore: !already_raw,
        };
        // A reply that misses the deadline would be typed into the prompt. Over a network it
        // easily does, so a remote session does not ask for colors.
        let ask_colors = std::env::var_os("SSH_CONNECTION").is_none_or(|value| value.is_empty());
        let mut text = String::new();
        let mut pending = Vec::new();
        // The cell size reply precedes the DA1 sentinel so the read stops after both.
        let first = if ask_colors {
            "\x1b]11;?\x1b\\\x1b[16t\x1b[c"
        } else {
            "\x1b[16t\x1b[c"
        };
        let mut replies = ask(first, &mut text, &mut pending, |replies| {
            !ask_colors || replies.background.is_some()
        });
        // Only a terminal that knows the question gets the other sixteen.
        if replies.background.is_some() {
            let mut colors = (0..PALETTE_SIZE)
                .map(|index| format!("\x1b]4;{index};?\x1b\\"))
                .collect::<String>();
            colors.push_str("\x1b[c");
            replies = ask(&colors, &mut text, &mut pending, |replies| {
                replies.device_attributes > 1 && replies.colors.iter().all(Option::is_some)
            });
        }
        pending.extend_from_slice(&replies.typed);
        (
            assemble_palette(replies.background, &replies.colors),
            KeyboardSupport::Unknown,
            pending,
            replies.support,
        )
    }

    /// Send `query` and add the characters that come back to `text`, until the device attributes
    /// are there and `complete` holds, or time runs out. Returns what all of `text` says.
    fn ask(
        query: &str,
        text: &mut String,
        pending: &mut Vec<u8>,
        complete: impl Fn(&Replies) -> bool,
    ) -> Replies {
        let answered = Replies::read(text).device_attributes;
        let mut stdout = io::stdout();
        if stdout.write_all(query.as_bytes()).is_err() || stdout.flush().is_err() {
            return Replies::read(text);
        }
        let mut deadline = Instant::now() + QUERY_TIMEOUT;
        let mut attributes_arrived = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || !matches!(event::poll(remaining), Ok(true)) {
                break;
            }
            let Ok(event) = event::read() else {
                break;
            };
            match event {
                Event::Key(key) if key.kind != KeyEventKind::Release => {
                    if let KeyCode::Char(character) = key.code {
                        text.push(character);
                        let replies = Replies::read(text);
                        if replies.device_attributes > answered {
                            if complete(&replies) {
                                return replies;
                            }
                            if !std::mem::replace(&mut attributes_arrived, true) {
                                deadline = deadline.min(Instant::now() + COLOR_GRACE);
                            }
                        }
                    } else if let Some(bytes) = pending_key_bytes(key.code) {
                        pending.extend(bytes);
                    }
                }
                _ => {}
            }
        }
        Replies::read(text)
    }

    /// The byte sequences a key pressed during the query keeps for the input loop.
    fn pending_key_bytes(code: KeyCode) -> Option<Vec<u8>> {
        Some(match code {
            KeyCode::Esc => b"\x1b".to_vec(),
            KeyCode::Enter => b"\r".to_vec(),
            KeyCode::Tab => b"\t".to_vec(),
            KeyCode::Backspace => b"\x7f".to_vec(),
            KeyCode::Up => b"\x1b[A".to_vec(),
            KeyCode::Down => b"\x1b[B".to_vec(),
            KeyCode::Right => b"\x1b[C".to_vec(),
            KeyCode::Left => b"\x1b[D".to_vec(),
            KeyCode::Home => b"\x1b[H".to_vec(),
            KeyCode::End => b"\x1b[F".to_vec(),
            KeyCode::Delete => b"\x1b[3~".to_vec(),
            _ => return None,
        })
    }

    /// The end of the color reply that starts at `start`, with the `\` that is left of its
    /// terminator. A reply that ends with a BEL has lost it, so the colors themselves decide.
    fn color_reply_end(text: &str, start: usize) -> Option<usize> {
        let bytes = text.as_bytes();
        let body = text.get(start..)?.strip_prefix(']')?;
        let (target, _) = body.split_once(";rgb:")?;
        let is_color = target == "11"
            || target.strip_prefix("4;").is_some_and(|index| {
                !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
            });
        if !is_color {
            return None;
        }
        let mut end = start + 1 + target.len() + ";rgb:".len();
        for channel in 0..3 {
            if channel > 0 {
                (bytes.get(end) == Some(&b'/')).then_some(())?;
                end += 1;
            }
            let digits = bytes[end..]
                .iter()
                .take(4)
                .take_while(|byte| byte.is_ascii_hexdigit())
                .count();
            (digits > 0).then_some(())?;
            end += digits;
        }
        Some(end + usize::from(bytes.get(end) == Some(&b'\\')))
    }

    /// The ranges of complete replies in a character stream that lost its control characters.
    fn reply_ranges(text: &str) -> Vec<(usize, usize)> {
        let bytes = text.as_bytes();
        let mut ranges = Vec::new();
        let mut index = 0;
        while index + 2 < bytes.len() {
            if bytes[index] == b']'
                && let Some(end) = color_reply_end(text, index)
            {
                ranges.push((index, end));
                index = end;
                continue;
            }
            if bytes[index] == b'[' {
                let body_start = index + 1;
                let final_byte = match bytes[body_start] {
                    b'?' => b'c',
                    b'6' if bytes.get(body_start + 1) == Some(&b';') => b't',
                    _ => 0,
                };
                if final_byte != 0 {
                    let mut end = body_start + 1;
                    while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end] == b';') {
                        end += 1;
                    }
                    if end < bytes.len() && bytes[end] == final_byte {
                        ranges.push((index, end + 1));
                        index = end + 1;
                        continue;
                    }
                }
            }
            index += 1;
        }
        ranges
    }

    /// What a stream of characters says about the terminal, and what the user typed into it.
    #[derive(Default)]
    pub(super) struct Replies {
        pub(super) background: Option<(u8, u8, u8)>,
        pub(super) colors: [Option<(u8, u8, u8)>; PALETTE_SIZE],
        pub(super) support: TerminalImageSupport,
        /// How many device attributes replies, which end the answer to a query, arrived.
        device_attributes: usize,
        /// Everything else, for the input loop.
        pub(super) typed: Vec<u8>,
    }

    impl Replies {
        pub(super) fn read(text: &str) -> Self {
            let mut replies = Self::default();
            let mut cursor = 0;
            for (start, end) in reply_ranges(text) {
                replies
                    .typed
                    .extend_from_slice(&text.as_bytes()[cursor..start]);
                cursor = end;
                replies.record(&text[start..end]);
            }
            replies.typed.extend_from_slice(&text.as_bytes()[cursor..]);
            replies
        }

        fn record(&mut self, body: &str) {
            if body.starts_with(']') {
                let sequence = format!("\x1b{}\x07", body.trim_end_matches('\\'));
                match parse_osc_color_reply(sequence.as_bytes()) {
                    Some((ColorTarget::Background, color)) => self.background = Some(color),
                    Some((ColorTarget::Palette(slot), color)) => {
                        self.colors[usize::from(slot)] = Some(color);
                    }
                    None => {}
                }
                return;
            }
            let sequence = format!("\x1b{body}");
            if is_device_attributes_reply(sequence.as_bytes()) {
                self.device_attributes += 1;
                self.support.sixel |= da1_reports_sixel(sequence.as_bytes());
            } else if let Some(cell_pixels) = parse_cell_size_reply(sequence.as_bytes()) {
                self.support.cell_pixels = Some(cell_pixels);
            }
        }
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

    fn read_chunks(
        chunks: &[&[u8]],
    ) -> (
        Option<TerminalPalette>,
        KeyboardSupport,
        Vec<u8>,
        TerminalImageSupport,
    ) {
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
    fn assembles_a_palette_from_chunked_replies() {
        let bytes = complete_replies();
        let chunks = bytes.chunks(7).collect::<Vec<_>>();
        let (palette, _, pending, support) = read_chunks(&chunks);
        let palette = palette.expect("complete replies assemble a palette");
        assert_eq!(palette.background, (0x1e, 0x1e, 0x2e));
        assert_eq!(palette.colors, Some([(0x0a, 0x0b, 0x0c); 16]));
        assert!(pending.is_empty(), "replies must not leak into input");
        assert_eq!(support, TerminalImageSupport::default());
    }

    #[test]
    fn reads_sixel_support_and_the_cell_size_from_the_replies() {
        let mut bytes = b"\x1b[6;20;10t".to_vec();
        bytes.extend_from_slice(b"\x1b[?61;4;6;7;14;21;22;23;24;28;32;42;52c");
        let (_, keyboard, pending, support) = read_chunks(&[&bytes]);
        assert_eq!(keyboard, KeyboardSupport::Legacy);
        assert!(pending.is_empty());
        assert_eq!(
            support,
            TerminalImageSupport {
                sixel: true,
                cell_pixels: Some((10, 20)),
            },
            "Windows Terminal's DA1 advertises attribute 4 and CSI 16 t reports 20×10"
        );
    }

    #[test]
    fn a_da1_without_attribute_four_reports_no_sixel() {
        let bytes = b"\x1b[?62;1;2c";
        let (_, _, _, support) = read_chunks(&[bytes]);
        assert!(!support.sixel);
        assert_eq!(support.cell_pixels, None);
    }

    #[test]
    fn keeps_non_reply_input_for_the_tui() {
        let mut bytes = b"a".to_vec();
        bytes.extend(reply("rgb:1010/2020/3030"));
        bytes.extend_from_slice(b"\x1b[A");
        bytes.extend_from_slice(b"\x1b]4;0;rgb:0000/0000/0000\x07");
        bytes.extend_from_slice(b"\x1b[?1;2c");
        bytes.push(b'z');
        let (_, keyboard, pending, _) = read_chunks(&[&bytes]);
        assert_eq!(keyboard, KeyboardSupport::Legacy);
        assert_eq!(pending, b"a\x1b[Az");
    }

    #[cfg(windows)]
    #[test]
    fn windows_replies_lose_their_control_characters_and_keep_typed_keys() {
        // As Windows Terminal and the classic console answer, with the second color ended by
        // a BEL, which other terminals prefer and which leaves no trace.
        let replies = platform::Replies::read(
            r"x]11;rgb:fafa/fafa/f0f0\]4;1;rgb:c5c5/0f0f/1f1f]4;15;rgb:f2f2/f2f2/f2f2\[6;20;10t[?61;4;6;7;14;21;22;23;24;28;32;42;52cy]4",
        );
        assert_eq!(
            replies.support,
            TerminalImageSupport {
                sixel: true,
                cell_pixels: Some((10, 20)),
            }
        );
        assert_eq!(replies.background, Some((0xfa, 0xfa, 0xf0)));
        assert_eq!(replies.colors[1], Some((0xc5, 0x0f, 0x1f)));
        assert_eq!(replies.colors[15], Some((0xf2, 0xf2, 0xf2)));
        assert_eq!(replies.colors[2], None);
        assert_eq!(
            replies.typed, b"xy]4",
            "typed characters stay for the input loop"
        );
    }
}
