use std::{
    mem::size_of,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

use crate::protocol::computer_use::{Delivery, ErrorCode};
use anyhow::{Context, Result, anyhow, ensure};
use windows::Win32::{
    Foundation::{HWND, POINT},
    Graphics::Gdi::{MONITOR_DEFAULTTONULL, MonitorFromPoint},
    UI::{
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, GetKeyboardLayout, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE,
            KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP,
            KEYEVENTF_UNICODE, MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL,
            MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP,
            MOUSEEVENTF_MOVE, MOUSEEVENTF_MOVE_NOCOALESCE, MOUSEEVENTF_RIGHTDOWN,
            MOUSEEVENTF_RIGHTUP, MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput,
            VIRTUAL_KEY, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_F1,
            VK_HOME, VK_INSERT, VK_LBUTTON, VK_LEFT, VK_LWIN, VK_MBUTTON, VK_MENU, VK_NEXT,
            VK_PRIOR, VK_RBUTTON, VK_RETURN, VK_RIGHT, VK_RWIN, VK_SHIFT, VK_SPACE, VK_TAB, VK_UP,
            VK_V, VkKeyScanExW,
        },
        WindowsAndMessaging::{
            GA_ROOT, GUITHREADINFO, GetAncestor, GetForegroundWindow, GetGUIThreadInfo,
            GetWindowThreadProcessId, WindowFromPoint,
        },
    },
};

use super::{
    Geometry, Input, Source, Target, clipboard, display_contains_window, input_cancelled,
    input_failure, picker::PickedCapture, session_watch, virtual_desktop, window_bounds,
};
use crate::desktop::{Button, Modifier, Point};

pub(super) enum Action<'a> {
    Input(&'a Input),
    Paste(&'a str),
}

pub(super) fn perform(
    held: &mut HeldInput,
    session_watch: Option<&session_watch::SessionWatch>,
    picked: Option<&PickedCapture>,
    target: &Target,
    geometry: Geometry,
    action: Action<'_>,
    cancelled: &AtomicBool,
) -> Result<()> {
    let mut context = ActionContext {
        target,
        geometry,
        session_watch,
        picked,
        cancelled,
        delivery: Delivery::NotSent,
    };
    if !held.releases.is_empty() {
        context.delivery = Delivery::Unknown;
        return Err(context.failure(
            ErrorCode::DeliveryUnknown,
            anyhow!("Windows did not confirm release of previous input"),
        ));
    }
    let action = match action {
        Action::Input(action) => action,
        Action::Paste(text) => return context.paste(held, text),
    };
    match action {
        Input::Move { point } => context.move_to(*point),
        Input::Click {
            point,
            button,
            count,
        } => {
            ensure!((1..=2).contains(count), "unsupported Windows click count");
            let (key, down, up) = button_events(*button);
            context.ensure_keys_free(&[key])?;
            for _ in 0..*count {
                let motion = context.motion(*point)?;
                held.press(&mut context, &[motion, down], up)?;
                context.release(held)?;
            }
            Ok(())
        }
        Input::Drag { path } => {
            let (start, rest) = path.split_first().context("empty Windows drag path")?;
            ensure!(!rest.is_empty(), "Windows drag requires two or more points");
            for point in path {
                context.pointer(*point)?;
            }
            let (key, down, up) = button_events(Button::Left);
            context.ensure_keys_free(&[key])?;
            let motion = context.motion(*start)?;
            held.press(&mut context, &[motion, down], up)?;
            let drag = (|| -> Result<()> {
                for point in rest {
                    context.move_to(*point)?;
                }
                Ok(())
            })();
            // Always release the held mouse button even if an intermediate move fails.
            let release = context.release(held);
            if held.has_pending_releases() {
                // An unconfirmed release takes priority over a failed move.
                release.and(drag)
            } else {
                drag.and(release)
            }
        }
        Input::Scroll {
            point,
            delta_x,
            delta_y,
        } => {
            let vertical = delta_y
                .checked_mul(-120)
                .context("Windows vertical scroll amount out of range")?;
            let horizontal = delta_x
                .checked_mul(120)
                .context("Windows horizontal scroll amount out of range")?;
            context.ensure_keys_free(&[])?;
            let mut events = vec![context.motion(*point)?];
            if vertical != 0 {
                events.push(mouse(MOUSEEVENTF_WHEEL, 0, 0, vertical));
            }
            if horizontal != 0 {
                events.push(mouse(MOUSEEVENTF_HWHEEL, 0, 0, horizontal));
            }
            // Windows may deliver wheel messages to the focused window.
            context.keyboard(None)?;
            context.send(&events)
        }
        Input::Keypress {
            key,
            modifiers,
            hold_ms,
        } => context.keypress(held, key, modifiers, *hold_ms),
        Input::Type { text } => context.type_text(held, text),
    }
}

struct ActionContext<'a> {
    target: &'a Target,
    geometry: Geometry,
    session_watch: Option<&'a session_watch::SessionWatch>,
    picked: Option<&'a PickedCapture>,
    cancelled: &'a AtomicBool,
    delivery: Delivery,
}

impl ActionContext<'_> {
    fn failure(&self, code: ErrorCode, error: anyhow::Error) -> anyhow::Error {
        input_failure(code, error, self.delivery)
    }

    fn check_cancelled(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(input_cancelled(self.delivery));
        }
        Ok(())
    }

    fn check_session(&self) -> Result<()> {
        self.check_cancelled()?;
        session_watch::validate(self.session_watch)
            .map_err(|error| self.failure(ErrorCode::TargetUnsafe, error))?;
        if let Some(picked) = self.picked {
            picked
                .validate()
                .map_err(|error| self.failure(ErrorCode::TargetUnsafe, error))?;
        }
        Ok(())
    }

    fn source(&self) -> Result<Source> {
        self.check_session()?;
        let source = Source::resolve(self.target)
            .map_err(|error| self.failure(ErrorCode::TargetChanged, error))?;
        let current = source
            .geometry()
            .map_err(|error| self.failure(ErrorCode::TargetChanged, error))?;
        if self.geometry != current {
            return Err(self.failure(
                ErrorCode::FrameStale,
                anyhow!("Windows target geometry changed"),
            ));
        }
        Ok(source)
    }

    fn pointer(&self, point: Point) -> Result<POINT> {
        let source = self.source()?;
        let physical = physical_point(self.geometry, point)
            .map_err(|error| self.failure(ErrorCode::FrameStale, error))?;
        let belongs = unsafe {
            match source {
                Source::Window { handle, .. } => {
                    GetForegroundWindow() == handle
                        && GetAncestor(WindowFromPoint(physical), GA_ROOT) == handle
                }
                Source::Display(handle) => {
                    MonitorFromPoint(physical, MONITOR_DEFAULTTONULL) == handle
                }
            }
        };
        if !belongs {
            return Err(self.failure(
                ErrorCode::TargetUnsafe,
                anyhow!("point no longer reaches the authorized Windows target"),
            ));
        }
        Ok(physical)
    }

    fn keyboard(&self, expected: Option<HWND>) -> Result<HWND> {
        let source = self.source()?;
        let foreground = unsafe { GetForegroundWindow() };
        let belongs = !foreground.is_invalid()
            && match source {
                Source::Window { handle, .. } => foreground == handle,
                // A window on two displays can have keyboard focus outside the shared pixels.
                Source::Display(_) => window_bounds(foreground)
                    .is_ok_and(|bounds| display_contains_window(self.geometry, bounds)),
            };
        if !belongs
            || expected.is_some_and(|expected| expected != foreground)
            || unsafe { GetForegroundWindow() } != foreground
        {
            return Err(self.failure(
                ErrorCode::TargetUnsafe,
                anyhow!("keyboard focus moved away from the authorized Windows target"),
            ));
        }
        self.check_cancelled()?;
        Ok(foreground)
    }

    fn paste_focus(&self) -> Result<(HWND, HWND)> {
        let foreground = self.keyboard(None)?;
        let mut gui = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetGUIThreadInfo(0, &mut gui) }
            .context("read the Windows foreground keyboard focus")
            .map_err(|error| self.failure(ErrorCode::TargetUnsafe, error))?;
        if gui.hwndActive != foreground
            || gui.hwndFocus.is_invalid()
            || unsafe { GetAncestor(gui.hwndFocus, GA_ROOT) } != foreground
            || unsafe { GetForegroundWindow() } != foreground
        {
            return Err(self.failure(
                ErrorCode::TargetUnsafe,
                anyhow!("Windows keyboard focus is outside the paste target"),
            ));
        }
        Ok((foreground, gui.hwndFocus))
    }

    fn paste(&mut self, held: &mut HeldInput, text: &str) -> Result<()> {
        let focus = self.paste_focus()?;
        let check_focus = || {
            if self.paste_focus()? != focus {
                return Err(self.failure(
                    ErrorCode::TargetUnsafe,
                    anyhow!("Windows keyboard focus changed during paste"),
                ));
            }
            self.ensure_keys_free(&[VK_V])?;
            self.check_cancelled()
        };
        check_focus()?;
        let owner = clipboard::write(text, check_focus)?;
        // Queue the whole shortcut together so other input cannot interleave its events.
        let events = [
            keyboard_event(VK_CONTROL, false),
            keyboard_event(VK_V, false),
            keyboard_event(VK_V, true),
            keyboard_event(VK_CONTROL, true),
        ];
        if check_focus().is_err() || !owner.is_current() || self.check_cancelled().is_err() {
            return Err(clipboard::changed(self.delivery));
        }
        let sent = send_input(&events);
        match sent {
            1 | 3 => held.releases.push(events[3]),
            2 => held.releases.extend([events[3], events[2]]),
            _ => (),
        }
        if self.check_delivery(events.len(), sent).is_err() {
            let _ = held.release();
            return Err(clipboard::changed(self.delivery));
        }
        Ok(())
    }

    fn move_to(&mut self, point: Point) -> Result<()> {
        self.send(&[self.motion(point)?])
    }

    fn motion(&self, point: Point) -> Result<INPUT> {
        let physical = self.pointer(point)?;
        let [x, y, width, height] = virtual_desktop();
        let absolute_x = absolute_coordinate(physical.x, x, width)
            .map_err(|error| self.failure(ErrorCode::FrameStale, error))?;
        let absolute_y = absolute_coordinate(physical.y, y, height)
            .map_err(|error| self.failure(ErrorCode::FrameStale, error))?;
        Ok(mouse(
            MOUSEEVENTF_MOVE
                | MOUSEEVENTF_ABSOLUTE
                | MOUSEEVENTF_VIRTUALDESK
                | MOUSEEVENTF_MOVE_NOCOALESCE,
            absolute_x,
            absolute_y,
            0,
        ))
    }

    fn send(&mut self, events: &[INPUT]) -> Result<()> {
        self.check_session()?;
        let sent = send_input(events);
        self.check_delivery(events.len(), sent)
    }

    fn check_delivery(&mut self, expected: usize, sent: usize) -> Result<()> {
        match step_delivery_outcome(&mut self.delivery, expected, sent) {
            Ok(()) => Ok(()),
            Err(code) => Err(self.failure(
                code,
                anyhow!("Windows accepted {sent} of {expected} input events; the target may be blocked by desktop or integrity protections"),
            )),
        }
    }

    fn release(&mut self, held: &mut HeldInput) -> Result<()> {
        if let Err(error) = held.release() {
            self.delivery = Delivery::Unknown;
            return Err(self.failure(ErrorCode::DeliveryUnknown, error));
        }
        self.check_cancelled()
    }

    fn keypress(
        &mut self,
        held: &mut HeldInput,
        key: &str,
        modifiers: &[Modifier],
        hold_ms: u32,
    ) -> Result<()> {
        let foreground = self.keyboard(None)?;
        let (key, layout_modifiers) = virtual_key(key, foreground)
            .map_err(|error| self.failure(ErrorCode::CapabilityUnavailable, error))?;
        let mut keys = Vec::with_capacity(5);
        for modifier in modifiers.iter().copied().map(modifier_key) {
            if !keys.contains(&modifier) {
                keys.push(modifier);
            }
        }
        for (mask, key) in [(1, VK_SHIFT), (2, VK_CONTROL), (4, VK_MENU)] {
            if layout_modifiers & mask != 0 && !keys.contains(&key) {
                keys.push(key);
            }
        }
        if !keys.contains(&key) {
            keys.push(key);
        }
        self.ensure_keys_free(&keys)?;

        let gesture = (|| {
            for key in keys {
                self.keyboard(Some(foreground))?;
                let sent = send_input(&[keyboard_event(key, false)]);
                self.check_delivery(1, sent)?;
                held.releases.push(keyboard_event(key, true));
            }
            let deadline = Instant::now() + Duration::from_millis(u64::from(hold_ms));
            while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
                self.keyboard(Some(foreground))?;
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            Ok(())
        })();
        if held.has_pending_releases() {
            self.release(held)?;
        }
        gesture
    }

    fn ensure_keys_free(&self, keys: &[VIRTUAL_KEY]) -> Result<()> {
        // Preserve modifiers the user is already holding and avoid modifying their chord.
        for key in keys
            .iter()
            .chain([VK_CONTROL, VK_SHIFT, VK_MENU, VK_LWIN, VK_RWIN].iter())
        {
            if unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0 {
                return Err(self.failure(
                    ErrorCode::TargetUnsafe,
                    anyhow!("physical keys are currently held on the Windows desktop"),
                ));
            }
        }
        Ok(())
    }

    fn type_text(&mut self, held: &mut HeldInput, text: &str) -> Result<()> {
        let mut characters = text.chars().peekable();
        let mut foreground = None;
        while characters.peek().is_some() {
            self.ensure_keys_free(&[])?;
            let mut events = Vec::with_capacity(64);
            for character in characters.by_ref().take(16) {
                let mut utf16 = [0; 2];
                for &mut unit in character.encode_utf16(&mut utf16) {
                    events.push(keyboard(VIRTUAL_KEY(0), unit, KEYEVENTF_UNICODE));
                    events.push(keyboard(
                        VIRTUAL_KEY(0),
                        unit,
                        KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                    ));
                }
            }
            foreground = Some(self.keyboard(foreground)?);
            let sent = send_input(&events);
            if !sent.is_multiple_of(2)
                && let Some(release) = events.get(sent)
            {
                held.releases.push(*release);
                let _ = held.release();
            }
            self.check_delivery(events.len(), sent)?;
        }
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct HeldInput {
    releases: Vec<INPUT>,
}

impl HeldInput {
    pub(super) fn has_pending_releases(&self) -> bool {
        !self.releases.is_empty()
    }

    fn press(
        &mut self,
        context: &mut ActionContext<'_>,
        events: &[INPUT],
        up: INPUT,
    ) -> Result<()> {
        // The down event is last. A partial prefix cannot hold the button or key.
        context.send(events)?;
        self.releases.push(up);
        Ok(())
    }

    pub(super) fn release(&mut self) -> Result<()> {
        // Release our own input even if focus changed or the action was cancelled.
        self.release_with(|event| send_input(std::slice::from_ref(event)) == 1);
        ensure!(
            self.releases.is_empty(),
            "Windows did not accept all held input releases"
        );
        Ok(())
    }

    fn release_with(&mut self, mut send: impl FnMut(&INPUT) -> bool) {
        for index in (0..self.releases.len()).rev() {
            if send(&self.releases[index]) {
                self.releases.remove(index);
            }
        }
    }
}

fn send_input(events: &[INPUT]) -> usize {
    unsafe { SendInput(events, size_of::<INPUT>() as i32) as usize }
}

fn physical_point(geometry: Geometry, point: Point) -> Result<POINT> {
    ensure!(
        point.x < geometry.width && point.y < geometry.height,
        "point lies outside the Windows capture"
    );
    Ok(POINT {
        x: (i64::from(geometry.x) + i64::from(point.x)).try_into()?,
        y: (i64::from(geometry.y) + i64::from(point.y)).try_into()?,
    })
}

fn absolute_coordinate(pixel: i32, origin: i32, length: i32) -> Result<i32> {
    let offset = i64::from(pixel) - i64::from(origin);
    let length = i64::from(length);
    ensure!(
        (0..length).contains(&offset) && length <= 65_536,
        "point lies outside the Windows virtual desktop"
    );
    // SendInput uses a normalized virtual-desktop range. Select the center of the pixel.
    Ok(((offset * 65_536 + 32_768) / length) as i32)
}

fn mouse(flags: MOUSE_EVENT_FLAGS, x: i32, y: i32, data: i32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: x,
                dy: y,
                mouseData: data as u32,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn button_events(button: Button) -> (VIRTUAL_KEY, INPUT, INPUT) {
    let (key, down, up) = match button {
        Button::Left => (VK_LBUTTON, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP),
        Button::Right => (VK_RBUTTON, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP),
        Button::Middle => (VK_MBUTTON, MOUSEEVENTF_MIDDLEDOWN, MOUSEEVENTF_MIDDLEUP),
    };
    (key, mouse(down, 0, 0, 0), mouse(up, 0, 0, 0))
}

fn keyboard(key: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn keyboard_event(key: VIRTUAL_KEY, key_up: bool) -> INPUT {
    let mut flags = KEYBD_EVENT_FLAGS(0);
    if matches!(
        key,
        VK_END
            | VK_HOME
            | VK_LEFT
            | VK_UP
            | VK_RIGHT
            | VK_DOWN
            | VK_PRIOR
            | VK_NEXT
            | VK_INSERT
            | VK_DELETE
            | VK_LWIN
            | VK_RWIN
    ) {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    keyboard(key, 0, flags)
}

fn modifier_key(modifier: Modifier) -> VIRTUAL_KEY {
    match modifier {
        Modifier::Ctrl => VK_CONTROL,
        Modifier::Shift => VK_SHIFT,
        Modifier::Alt => VK_MENU,
        Modifier::Meta => VK_LWIN,
    }
}

fn virtual_key(name: &str, foreground: HWND) -> Result<(VIRTUAL_KEY, u8)> {
    let named = match name {
        "Enter" => VK_RETURN,
        "Escape" => VK_ESCAPE,
        "Tab" => VK_TAB,
        "Space" => VK_SPACE,
        "Backspace" => VK_BACK,
        "Delete" => VK_DELETE,
        "Insert" => VK_INSERT,
        "Home" => VK_HOME,
        "End" => VK_END,
        "PageUp" => VK_PRIOR,
        "PageDown" => VK_NEXT,
        "ArrowLeft" => VK_LEFT,
        "ArrowRight" => VK_RIGHT,
        "ArrowUp" => VK_UP,
        "ArrowDown" => VK_DOWN,
        "Ctrl" => VK_CONTROL,
        "Shift" => VK_SHIFT,
        "Alt" => VK_MENU,
        "Meta" => VK_LWIN,
        _ => {
            if let Some(number) = name
                .strip_prefix('F')
                .and_then(|value| value.parse::<u16>().ok())
                && (1..=24).contains(&number)
            {
                return Ok((VIRTUAL_KEY(VK_F1.0 + number - 1), 0));
            }
            let mut code_units = name.encode_utf16();
            let unit = code_units.next().context("Windows key name is empty")?;
            ensure!(code_units.next().is_none(), "unsupported Windows key name");
            let thread_id = unsafe { GetWindowThreadProcessId(foreground, None) };
            let layout = unsafe { GetKeyboardLayout(thread_id) };
            let translated = unsafe { VkKeyScanExW(unit, layout) };
            ensure!(
                translated != -1 && translated >> 8 & !7 == 0,
                "key is not available on the Windows target's keyboard layout"
            );
            return Ok((
                VIRTUAL_KEY((translated & 255) as u16),
                (translated >> 8) as u8,
            ));
        }
    };
    Ok((named, 0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_only_unconfirmed_releases() {
        let mut held = HeldInput {
            releases: vec![
                keyboard_event(VK_CONTROL, true),
                keyboard_event(VK_SHIFT, true),
                keyboard_event(VK_MENU, true),
            ],
        };
        let mut attempted = Vec::new();
        held.release_with(|event| {
            let key = unsafe { event.Anonymous.ki.wVk };
            attempted.push(key);
            key == VK_SHIFT
        });
        assert_eq!(attempted, [VK_MENU, VK_SHIFT, VK_CONTROL]);

        attempted.clear();
        held.release_with(|event| {
            attempted.push(unsafe { event.Anonymous.ki.wVk });
            true
        });
        assert_eq!(attempted, [VK_MENU, VK_CONTROL]);
        assert!(held.releases.is_empty());
    }

    #[test]
    fn maps_coordinates_on_a_display_left_of_the_primary() {
        let geometry = Geometry {
            x: -1600,
            y: -200,
            width: 1600,
            height: 900,
            revision: 1,
        };
        let point = physical_point(geometry, Point { x: 120, y: 334 }).unwrap();
        assert_eq!((point.x, point.y), (-1480, 134));

        let normalized = absolute_coordinate(point.x, -1600, 3520).unwrap();
        assert_eq!(normalized * 3520 / 65_536, 120);
        assert!(absolute_coordinate(-1601, -1600, 3520).is_err());
        assert!(absolute_coordinate(1920, -1600, 3520).is_err());
    }

    #[test]
    fn rejects_frame_points_on_the_right_or_bottom_edge() {
        let geometry = Geometry {
            x: 50,
            y: 100,
            width: 800,
            height: 600,
            revision: 1,
        };
        assert!(physical_point(geometry, Point { x: 800, y: 599 }).is_err());
        assert!(physical_point(geometry, Point { x: 799, y: 600 }).is_err());
    }

    #[test]
    fn display_keyboard_requires_the_entire_window_inside_physical_bounds() {
        use windows::Win32::Foundation::RECT;

        let display = Geometry {
            x: -1600,
            y: -200,
            width: 1600,
            height: 900,
            revision: 1,
        };
        let inside = RECT {
            left: -1600,
            top: -200,
            right: 0,
            bottom: 700,
        };
        assert!(display_contains_window(display, inside));
        for outside in [
            RECT {
                left: -1601,
                ..inside
            },
            RECT {
                top: -201,
                ..inside
            },
            RECT { right: 1, ..inside },
            RECT {
                bottom: 701,
                ..inside
            },
            RECT { left: 0, ..inside },
        ] {
            assert!(!display_contains_window(display, outside));
        }
    }

    #[test]
    fn partial_multi_step_delivery_reports_unknown_instead_of_sent() {
        let mut initial_fail = Delivery::NotSent;
        assert_eq!(
            step_delivery_outcome(&mut initial_fail, 2, 0),
            Err(ErrorCode::TargetUnsafe)
        );
        assert_eq!(initial_fail, Delivery::NotSent);

        let mut multi_step = Delivery::NotSent;
        assert_eq!(step_delivery_outcome(&mut multi_step, 2, 2), Ok(()));
        assert_eq!(multi_step, Delivery::Unknown);
        assert_eq!(
            step_delivery_outcome(&mut multi_step, 2, 0),
            Err(ErrorCode::DeliveryUnknown)
        );
        assert_eq!(multi_step, Delivery::Unknown);
    }
}

fn step_delivery_outcome(
    delivery: &mut Delivery,
    expected: usize,
    sent: usize,
) -> std::result::Result<(), ErrorCode> {
    if sent == expected {
        if sent > 0 {
            *delivery = Delivery::Unknown;
        }
        return Ok(());
    }
    if sent != 0 {
        *delivery = Delivery::Unknown;
    }
    Err(if *delivery == Delivery::Unknown {
        ErrorCode::DeliveryUnknown
    } else {
        ErrorCode::TargetUnsafe
    })
}
