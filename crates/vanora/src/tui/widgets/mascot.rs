//! Vix, Vanora's mascot: a small fox whose face is the V of the old mark, ears at its top corners
//! and the face narrowing to the chin, its fur tinted along the ramp the mark was, from blue at the
//! top-left through violet and magenta to pink at the bottom-right.
//!
//! Vix's colours are its own, not the active theme's: they are the colours it was designed in, the
//! built-in dark theme's thinking ramp and text colour, so it looks the same in every theme and
//! terminal palette, the indexed system theme included, the way a logo keeps its colours.
//!
//! Vix opens the transcript beside the wordmark and closes the session on the exit banner. While
//! the welcome rows are on screen it shows what the tab is doing: it blinks now and then while
//! the tab is idle, its eyes glance from side to side, like reading, while the agent works, and an
//! ear flicks while the tab waits for the reader to answer. Each pose is a function of the time
//! since the tab opened, so a frame paints the pose its moment calls for and the event loop only
//! wakes when the next pose is due.

use std::{
    sync::OnceLock,
    time::{Duration, Instant},
};

use ratatui::{
    style::{Color, Style},
    text::Span,
};

use crate::tui::{App, RunState, theme, widgets::text};

/// The text rows Vix takes: eight pixel rows, two to a row of half blocks.
pub(crate) const ROWS: usize = 4;
/// The columns Vix takes.
pub(crate) const COLUMNS: usize = 13;

/// Vix at rest, one string per pixel row: `F` fur, `W` the light muzzle and cheeks, `K` the dark
/// eyes and nose, `.` nothing.
const ART: [&str; ROWS * 2] = [
    "F...........F",
    "FF.........FF",
    "FFF.......FFF",
    "FFFFFFFFFFFFF",
    "FFKKFFFFFKKFF",
    ".FFFWWWWWFFF.",
    "..FWWWWWWWF..",
    "....WWKWW....",
];
/// The pixel row the eyes sit on, and the first column of each eye looking ahead.
const EYE_ROW: usize = 4;
const EYES: [usize; 2] = [2, 9];

/// The ramp the fur is tinted with, from the top-left to the bottom-right: the dark theme's
/// `thinkingLow`, `thinkingMedium`, `thinkingHigh` and `thinkingXhigh`.
const FUR_RAMP: [&str; 4] = [
    "okhsl(232 45% 54%)",
    "okhsl(263 59% 56%)",
    "okhsl(295 73% 59%)",
    "okhsl(337 81% 61%)",
];
/// The light muzzle: the dark theme's `text`.
const MUZZLE: &str = "okhsl(234 3% 89%)";
/// The dark eyes and nose: the dark theme's panel.
const INK: &str = "okhsl(250 16% 20%)";

/// Vix's colours, worked out once from their OKHSL values.
struct Palette {
    fur: [Color; 4],
    muzzle: Color,
    ink: Color,
}

fn palette() -> &'static Palette {
    static PALETTE: OnceLock<Palette> = OnceLock::new();
    PALETTE.get_or_init(|| {
        let color = |spec| theme::fixed_color(spec).unwrap_or(Color::Reset);
        Palette {
            fur: FUR_RAMP.map(color),
            muzzle: color(MUZZLE),
            ink: color(INK),
        }
    })
}

/// How often Vix blinks, and how long a blink lasts.
const BLINK_PERIOD: Duration = Duration::from_millis(4_700);
const BLINK_LENGTH: Duration = Duration::from_millis(140);
/// While the agent works, how long the eyes rest on each glance.
const GLANCE_STEP: Duration = Duration::from_millis(520);
/// While the tab waits for the reader, how often an ear flicks, and how long the flick lasts.
const FLICK_PERIOD: Duration = Duration::from_millis(1_900);
const FLICK_LENGTH: Duration = Duration::from_millis(240);

/// Where Vix looks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Eyes {
    Ahead,
    Left,
    Right,
    Closed,
}

/// One frame of Vix.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Pose {
    pub(crate) eyes: Eyes,
    /// The right ear folded down, mid-flick.
    pub(crate) ear_flick: bool,
}

impl Pose {
    /// Vix at rest, looking ahead: the exit banner and every pose between moves.
    pub(crate) const STILL: Self = Self {
        eyes: Eyes::Ahead,
        ear_flick: false,
    };
}

/// What the tab is doing, as far as Vix shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Mood {
    Idle,
    Working,
    Waiting,
}

/// The mood the tab's state puts Vix in.
pub(crate) fn mood(app: &App) -> Mood {
    match app.state {
        RunState::Running | RunState::Connecting | RunState::Cancelling => Mood::Working,
        RunState::AwaitingInteraction => Mood::Waiting,
        RunState::Editing | RunState::Uncertain | RunState::Unavailable => Mood::Idle,
    }
}

/// Where `elapsed` falls in a cycle of `period` that ends in a stretch of `length`: whether it is
/// in that stretch, and how long until the stretch starts or ends.
fn cycle(elapsed: Duration, period: Duration, length: Duration) -> (bool, Duration) {
    let period_ms = period.as_millis().max(1);
    let phase = elapsed.as_millis() % period_ms;
    let start = period_ms - length.as_millis().min(period_ms);
    let (inside, until) = if phase >= start {
        (true, period_ms - phase)
    } else {
        (false, start - phase)
    };
    (inside, Duration::from_millis(until as u64))
}

/// The pose for `mood` at `elapsed` since the tab opened. Every cycle ends in its move, so a tab
/// that just opened shows Vix at rest.
pub(crate) fn pose(mood: Mood, elapsed: Duration) -> Pose {
    let (blinking, _) = cycle(elapsed, BLINK_PERIOD, BLINK_LENGTH);
    let eyes = if blinking {
        Eyes::Closed
    } else if mood == Mood::Working {
        let step = elapsed.as_millis() / GLANCE_STEP.as_millis();
        [Eyes::Ahead, Eyes::Left, Eyes::Ahead, Eyes::Right][(step % 4) as usize]
    } else {
        Eyes::Ahead
    };
    let ear_flick = mood == Mood::Waiting && cycle(elapsed, FLICK_PERIOD, FLICK_LENGTH).0;
    Pose { eyes, ear_flick }
}

/// How long the pose for `mood` holds after `elapsed`.
pub(crate) fn until_next_pose(mood: Mood, elapsed: Duration) -> Duration {
    let (_, mut until) = cycle(elapsed, BLINK_PERIOD, BLINK_LENGTH);
    if mood == Mood::Working {
        let step = GLANCE_STEP.as_millis();
        let left = step - elapsed.as_millis() % step;
        until = until.min(Duration::from_millis(left as u64));
    }
    if mood == Mood::Waiting {
        until = until.min(cycle(elapsed, FLICK_PERIOD, FLICK_LENGTH).1);
    }
    until.max(Duration::from_millis(1))
}

/// The pose the tab shows at `now`.
pub(crate) fn current_pose(app: &App, now: Instant) -> Pose {
    pose(mood(app), now.saturating_duration_since(app.mascot_epoch))
}

/// When the tab's pose next changes, measured from `now`.
pub(crate) fn next_pose_at(app: &App, now: Instant) -> Instant {
    now + until_next_pose(mood(app), now.saturating_duration_since(app.mascot_epoch))
}

/// Whether the last frame left Vix on screen: the welcome rows are drawn, wide enough for the
/// mascot, and the transcript is scrolled to show them.
pub(crate) fn on_screen(app: &App, width: usize) -> bool {
    if app.quiet_startup || width < super::header::MARK_MIN_WIDTH || app.document_rows == 0 {
        return false;
    }
    // The welcome block opens with a blank row, then Vix's rows.
    let top = app
        .document_rows
        .saturating_sub(app.transcript_rows + app.scroll_from_bottom);
    top <= ROWS
}

/// The pixel rows of `pose`.
fn pixels(pose: Pose) -> [[u8; COLUMNS]; ROWS * 2] {
    let mut rows = ART.map(|row| {
        let mut cells = [b'.'; COLUMNS];
        cells.copy_from_slice(row.as_bytes());
        cells
    });
    // The eyes go where the pose looks, and close into fur for a blink.
    let eye_row = &mut rows[EYE_ROW];
    for column in EYES {
        eye_row[column] = b'F';
        eye_row[column + 1] = b'F';
    }
    let shift: Option<isize> = match pose.eyes {
        Eyes::Ahead => Some(0),
        Eyes::Left => Some(-1),
        Eyes::Right => Some(1),
        Eyes::Closed => None,
    };
    if let Some(shift) = shift {
        for column in EYES {
            let column = column.saturating_add_signed(shift);
            eye_row[column] = b'K';
            eye_row[column + 1] = b'K';
        }
    }
    if pose.ear_flick {
        // The right ear's tip folds down.
        rows[0][COLUMNS - 1..].fill(b'.');
        rows[1][COLUMNS - 2..].fill(b'.');
    }
    rows
}

/// The colour of one pixel in text row `row`, or `None` for a hole the terminal's background
/// shows through.
///
/// Fur follows the ramp by its cell's place on the diagonal. Paint the face in RGB so its
/// pixels stay visible when the terminal background changes or is transparent.
fn pixel_color(pixel: u8, row: usize, column: usize) -> Option<Color> {
    let palette = palette();
    match pixel {
        b'F' => {
            let step = (column + row * 2) * palette.fur.len() / (COLUMNS + ROWS);
            Some(palette.fur[step.min(palette.fur.len() - 1)])
        }
        b'W' => Some(palette.muzzle),
        b'K' => Some(palette.ink),
        _ => None,
    }
}

/// Text row `row` of half blocks from the pixel rows `upper` and `lower`: the upper pixel paints
/// the foreground of `▀`, the lower one the background, and a cell with one pixel draws only it.
fn half_block_row(upper: &[u8; COLUMNS], lower: &[u8; COLUMNS], row: usize) -> Vec<Span<'static>> {
    (0..COLUMNS)
        .map(|column| {
            let top = pixel_color(upper[column], row, column);
            let bottom = pixel_color(lower[column], row, column);
            match (top, bottom) {
                (None, None) => text::plain(" "),
                (Some(top), None) => text::span(Style::new().fg(top), "▀"),
                (None, Some(bottom)) => text::span(Style::new().fg(bottom), "▄"),
                (Some(top), Some(bottom)) if top == bottom => text::span(Style::new().fg(top), "█"),
                (Some(top), Some(bottom)) => text::span(Style::new().fg(top).bg(bottom), "▀"),
            }
        })
        .collect()
}

/// Vix in `pose`, one row of spans per text row, each `COLUMNS` wide.
pub(crate) fn rows(pose: Pose) -> [Vec<Span<'static>>; ROWS] {
    let pixels = pixels(pose);
    std::array::from_fn(|row| half_block_row(&pixels[row * 2], &pixels[row * 2 + 1], row))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::widgets::equivalence::test_app;

    #[test]
    fn the_tab_state_sets_the_mood_and_the_scroll_decides_if_vix_shows() {
        let mut app = test_app();
        assert_eq!(mood(&app), Mood::Idle);
        app.state = RunState::Running;
        assert_eq!(mood(&app), Mood::Working);
        app.state = RunState::AwaitingInteraction;
        assert_eq!(mood(&app), Mood::Waiting);

        app.document_rows = 40;
        app.transcript_rows = 20;
        app.scroll_from_bottom = 20;
        assert!(on_screen(&app, 80), "scrolled to the top");
        app.scroll_from_bottom = 0;
        assert!(!on_screen(&app, 80), "the welcome rows scrolled away");
        app.document_rows = 12;
        assert!(on_screen(&app, 80), "a short document shows them");
        assert!(!on_screen(&app, 40), "too narrow for the mascot");
        app.quiet_startup = true;
        assert!(!on_screen(&app, 80));
    }
}
