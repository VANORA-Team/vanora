//! X11 capture and XTEST input on the selected graphical display.

mod accessibility;
mod clipboard;
pub(super) mod keyboard;

use std::{
    collections::HashMap,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

use crate::protocol::computer_use::{AccessibilityTree, Delivery, ErrorCode, Failure};
use anyhow::{Context, Result, bail, ensure};
use image::{Rgba, RgbaImage};
use uuid::Uuid;
use x11rb::{
    connection::{Connection, RequestConnection},
    protocol::{
        Event, composite,
        xproto::{
            self, Atom, AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, Format,
            GetGeometryReply, GetWindowAttributesReply, ImageFormat, ImageOrder, MapState,
            VisualClass, Visualid, Visualtype, Window,
        },
        xtest,
    },
    rust_connection::RustConnection,
};

use self::keyboard::{Key, Keymap};
use crate::computer_use::{
    AccessibilitySnapshot, Backend, BackendInputFailure, Button, Capabilities, Capture, Geometry,
    Input, Modifier, Point, Target, TargetKind,
};

const MAX_PIXELS: u64 = 16 * 1024 * 1024;
const MAX_WINDOWS: usize = 256;
const MAX_STEPS: u32 = 32;
const MAX_WINDOW_DEPTH: usize = 64;

struct Atoms {
    clients: Atom,
    title: Atom,
    utf8: Atom,
}

struct Tracked {
    id: String,
    revision: u64,
}

pub(super) struct X11Backend {
    connection: RustConnection,
    display_name: Option<String>,
    screen: usize,
    desktop: Target,
    atoms: Atoms,
    windows: HashMap<Window, Tracked>,
    next_revision: u64,
    has_composite: bool,
    has_xtest: bool,
    held_keys: Vec<u8>,
    held_buttons: Vec<u8>,
    clipboard: Option<clipboard::Owner>,
    semantic_snapshot: Option<accessibility::LiveSnapshot>,
}

impl X11Backend {
    pub(super) fn connect(display: Option<&str>) -> Result<Self> {
        let (connection, screen) =
            RustConnection::connect(display).context("connect to X11 display")?;
        let has_composite = connection
            .extension_information(composite::X11_EXTENSION_NAME)?
            .is_some();
        if has_composite {
            let version = composite::query_version(&connection, 0, 4)?.reply()?;
            ensure!(
                version.major_version > 0 || version.minor_version >= 2,
                "X11 window capture requires Composite version 0.2"
            );
        }
        let has_xtest = connection
            .extension_information(xtest::X11_EXTENSION_NAME)?
            .is_some();
        if has_xtest {
            xtest::get_version(&connection, 2, 2)?.reply()?;
        }
        let atoms = Atoms {
            clients: connection
                .intern_atom(false, b"_NET_CLIENT_LIST")?
                .reply()?
                .atom,
            title: connection
                .intern_atom(false, b"_NET_WM_NAME")?
                .reply()?
                .atom,
            utf8: connection.intern_atom(false, b"UTF8_STRING")?.reply()?.atom,
        };
        Ok(Self {
            connection,
            display_name: display.map(str::to_owned),
            screen,
            desktop: Target {
                id: Uuid::new_v4().to_string(),
                title: "X11 display".to_owned(),
                kind: TargetKind::Display,
            },
            atoms,
            windows: HashMap::new(),
            next_revision: 0,
            has_composite,
            has_xtest,
            held_keys: Vec::new(),
            held_buttons: Vec::new(),
            clipboard: None,
            semantic_snapshot: None,
        })
    }

    fn root(&self) -> Window {
        self.connection.setup().roots[self.screen].root
    }

    fn clients(&self) -> Result<Vec<Window>> {
        Ok(self.client_list()?.0)
    }

    fn client_list(&self) -> Result<(Vec<Window>, bool)> {
        let root = self.root();
        let reply = self
            .connection
            .get_property(
                false,
                root,
                self.atoms.clients,
                AtomEnum::WINDOW,
                0,
                MAX_WINDOWS as u32,
            )?
            .reply()?;
        if let Some(windows) = reply.value32() {
            return Ok((windows.collect(), reply.bytes_after == 0));
        }

        // Xvfb and other bare test displays may not have an EWMH window manager.
        let mut windows = self.connection.query_tree(root)?.reply()?.children;
        let complete = windows.len() <= MAX_WINDOWS;
        windows.truncate(MAX_WINDOWS);
        Ok((windows, complete))
    }

    fn read_title(
        &self,
        window: Window,
        property: Atom,
        encoding: impl Into<Atom>,
    ) -> Result<String> {
        let title = self
            .connection
            .get_property(false, window, property, encoding, 0, 128)?
            .reply()?;
        Ok(String::from_utf8_lossy(&title.value)
            .chars()
            .filter(|character| !character.is_control())
            .collect())
    }

    fn track(&mut self, window: Window) -> Result<&Tracked> {
        if !self.windows.contains_key(&window) {
            self.connection
                .change_window_attributes(
                    window,
                    &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY),
                )?
                .check()?;
            self.next_revision += 1;
            self.windows.insert(
                window,
                Tracked {
                    id: Uuid::new_v4().to_string(),
                    revision: self.next_revision,
                },
            );
        }
        Ok(&self.windows[&window])
    }

    fn update_windows(&mut self) -> Result<()> {
        while let Some(event) = self.connection.poll_for_event()? {
            let window = match event {
                Event::DestroyNotify(event) => {
                    self.windows.remove(&event.window);
                    continue;
                }
                Event::ConfigureNotify(event) => event.window,
                Event::ReparentNotify(event) => event.window,
                Event::UnmapNotify(event) => event.window,
                Event::MapNotify(event) => event.window,
                _ => continue,
            };
            if let Some(tracked) = self.windows.get_mut(&window) {
                self.next_revision += 1;
                tracked.revision = self.next_revision;
            }
        }
        Ok(())
    }

    fn resolve(&mut self, target: &Target) -> Result<(Window, u64)> {
        self.update_windows()?;
        if target.kind == TargetKind::Display && target.id == self.desktop.id {
            return Ok((self.root(), 0));
        }
        if target.kind == TargetKind::Window
            && let Some((window, tracked)) = self
                .windows
                .iter()
                .find(|(_, tracked)| tracked.id == target.id)
        {
            return Ok((*window, tracked.revision));
        }
        bail!("X11 target is no longer available")
    }

    fn viewable(&self, window: Window) -> Result<GetWindowAttributesReply> {
        let attributes = self.connection.get_window_attributes(window)?.reply()?;
        ensure!(
            attributes.map_state == MapState::VIEWABLE
                && attributes.class == xproto::WindowClass::INPUT_OUTPUT,
            "X11 window is not viewable"
        );
        Ok(attributes)
    }

    fn geometry(&self, window: Window, revision: u64) -> Result<(Geometry, GetGeometryReply)> {
        let root = self.root();
        let drawable = self.connection.get_geometry(window)?.reply()?;
        let (x, y) = if window == root {
            (0, 0)
        } else {
            let pos = self
                .connection
                .translate_coordinates(window, root, 0, 0)?
                .reply()?;
            ensure!(pos.same_screen, "X11 target moved to a different screen");
            (i32::from(pos.dst_x), i32::from(pos.dst_y))
        };
        Ok((
            Geometry {
                x,
                y,
                width: u32::from(drawable.width),
                height: u32::from(drawable.height),
                revision,
            },
            drawable,
        ))
    }

    fn capture_pixmap(
        &self,
        window: Window,
        drawable: &GetGeometryReply,
        visual: Visualid,
    ) -> Result<RgbaImage> {
        ensure!(
            self.has_composite,
            "X11 server does not support safe window capture"
        );
        let pixmap = self.connection.generate_id()?;
        let named = composite::name_window_pixmap(&self.connection, window, pixmap)?.check();
        let redirected = named.is_err();
        if redirected {
            // With no compositor managing this window, automatic redirection
            // preserves output on the screen while exposing its own pixels.
            composite::redirect_window(&self.connection, window, composite::Redirect::AUTOMATIC)?
                .check()
                .context("redirect X11 window for capture")?;
        }

        let result = (|| -> Result<_> {
            if redirected {
                composite::name_window_pixmap(&self.connection, window, pixmap)?.check()?;
            }
            let result = (|| -> Result<_> {
                let backing = self.connection.get_geometry(pixmap)?.reply()?;
                let border = drawable.border_width.saturating_mul(2);
                let includes_border = backing.width == drawable.width.saturating_add(border)
                    && backing.height == drawable.height.saturating_add(border);
                let exact = backing.width == drawable.width && backing.height == drawable.height;
                ensure!(
                    includes_border || exact,
                    "X11 window changed size during capture"
                );
                let inset = if includes_border {
                    i16::try_from(drawable.border_width)?
                } else {
                    0
                };
                self.read_pixels(pixmap, inset, drawable.width, drawable.height, visual)
            })();
            let released = self.connection.free_pixmap(pixmap).and_then(|request| {
                request.ignore_error();
                self.connection.flush()
            });
            result.and_then(|image| {
                released?;
                Ok(image)
            })
        })();

        if redirected {
            composite::unredirect_window(&self.connection, window, composite::Redirect::AUTOMATIC)?
                .ignore_error();
            self.connection.flush()?;
        }
        result
    }

    fn read_pixels(
        &self,
        drawable: u32,
        inset: i16,
        width: u16,
        height: u16,
        visual_id: Visualid,
    ) -> Result<RgbaImage> {
        ensure!(
            width != 0 && height != 0 && u64::from(width) * u64::from(height) <= MAX_PIXELS,
            "X11 capture dimensions exceed the image limit"
        );
        let reply = self
            .connection
            .get_image(
                ImageFormat::Z_PIXMAP,
                drawable,
                inset,
                inset,
                width,
                height,
                u32::MAX,
            )?
            .reply()?;
        let setup = self.connection.setup();
        let format = setup
            .pixmap_formats
            .iter()
            .find(|format| format.depth == reply.depth)
            .context("X11 pixmap format is unavailable")?;
        let visual = setup.roots[self.screen]
            .allowed_depths
            .iter()
            .filter(|depth| depth.depth == reply.depth)
            .flat_map(|depth| &depth.visuals)
            .find(|visual| visual.visual_id == visual_id)
            .context("X11 capture visual is unavailable")?;
        pixels(
            &reply.data,
            format,
            visual,
            setup.image_byte_order,
            u32::from(width),
            u32::from(height),
        )
    }

    fn check_pointer(
        &self,
        window: Window,
        geometry: Geometry,
        point: Point,
    ) -> Result<(i16, i16)> {
        ensure!(
            point.x < geometry.width && point.y < geometry.height,
            "point is outside the X11 frame"
        );
        let x = i16::try_from(i64::from(geometry.x) + i64::from(point.x))?;
        let y = i16::try_from(i64::from(geometry.y) + i64::from(point.y))?;
        if window != self.root() {
            let screen = self.connection.get_geometry(self.root())?.reply()?;
            ensure!(
                x >= 0
                    && y >= 0
                    && u16::try_from(x)? < screen.width
                    && u16::try_from(y)? < screen.height,
                "X11 window point is off-screen"
            );
            let mut current = self.root();
            for _ in 0..MAX_WINDOW_DEPTH {
                let result = self
                    .connection
                    .translate_coordinates(self.root(), current, x, y)?
                    .reply()?;
                if result.child == window {
                    return Ok((x, y));
                }
                if !result.same_screen || result.child == 0 {
                    break;
                }
                current = result.child;
            }
            bail!("X11 point would hit another window");
        }
        Ok((x, y))
    }

    fn check_focus(&self, window: Window) -> Result<()> {
        if window == self.root() {
            return Ok(());
        }
        let focus = self.connection.get_input_focus()?.reply()?.focus;
        self.check_focus_ancestry(window, focus)
    }

    fn check_focus_ancestry(&self, window: Window, mut focus: Window) -> Result<()> {
        let root = self.root();
        for _ in 0..MAX_WINDOW_DEPTH {
            if focus == window {
                return Ok(());
            }
            if focus <= 1 || focus == root {
                break;
            }
            focus = self.connection.query_tree(focus)?.reply()?.parent;
        }
        bail!("X11 target does not have keyboard focus");
    }

    fn paste_focus(&self, window: Window) -> Result<Window> {
        let root = self.root();
        let focused = self.connection.get_input_focus()?.reply()?.focus;
        ensure!(
            focused > 1
                && focused != root
                && self.connection.query_tree(focused)?.reply()?.root == root,
            "No window on the authorized X11 display has keyboard focus"
        );
        if window != root {
            self.check_focus_ancestry(window, focused)?;
        }
        Ok(focused)
    }

    fn motion(&self, (x, y): (i16, i16)) -> Result<()> {
        xtest::fake_input(
            &self.connection,
            xproto::MOTION_NOTIFY_EVENT,
            0,
            0,
            self.root(),
            x,
            y,
            0,
        )?
        .check()?;
        Ok(())
    }

    fn button(&mut self, button: u8, pressed: bool) -> Result<()> {
        if pressed && !self.held_buttons.contains(&button) {
            self.held_buttons.push(button);
        }
        let kind = if pressed {
            xproto::BUTTON_PRESS_EVENT
        } else {
            xproto::BUTTON_RELEASE_EVENT
        };
        xtest::fake_input(&self.connection, kind, button, 0, self.root(), 0, 0, 0)?.check()?;
        if !pressed {
            self.held_buttons.retain(|held| *held != button);
        }
        Ok(())
    }

    fn key(&mut self, key: u8, pressed: bool) -> Result<()> {
        if pressed && !self.held_keys.contains(&key) {
            self.held_keys.push(key);
        }
        let kind = if pressed {
            xproto::KEY_PRESS_EVENT
        } else {
            xproto::KEY_RELEASE_EVENT
        };
        xtest::fake_input(&self.connection, kind, key, 0, self.root(), 0, 0, 0)?.check()?;
        if !pressed {
            self.held_keys.retain(|held| *held != key);
        }
        Ok(())
    }

    fn check_pressed(&self, mut codes: impl Iterator<Item = u8>) -> Result<()> {
        let pressed = self.connection.query_keymap()?.reply()?.keys;
        ensure!(
            codes.all(|key| pressed[usize::from(key) / 8] & (1 << (key % 8)) == 0),
            "X11 keyboard keys used by the action are already held"
        );
        Ok(())
    }

    fn check_paste_keys(&self, key: &Key) -> Result<()> {
        let modifiers = self.connection.get_modifier_mapping()?.reply()?.keycodes;
        self.check_pressed(
            key.codes()
                .chain(modifiers.into_iter().filter(|code| *code != 0)),
        )
    }

    fn press_key(&mut self, key: &Key, delay: u32, cancelled: &AtomicBool) -> Result<()> {
        for code in key.codes() {
            check_cancelled(cancelled)?;
            self.key(code, true)?;
        }
        wait(Duration::from_millis(u64::from(delay)), cancelled)?;
        for code in key.codes().rev() {
            self.key(code, false)?;
        }
        Ok(())
    }

    fn send(
        &mut self,
        window: Window,
        geometry: Geometry,
        input: &Input,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let unsafe_target = |error| input_error(ErrorCode::TargetUnsafe, Delivery::NotSent, error);
        let keyboard_error =
            |error| input_error(ErrorCode::CapabilityUnavailable, Delivery::NotSent, error);
        let point = |backend: &Self, point| {
            backend
                .check_pointer(window, geometry, point)
                .map_err(unsafe_target)
        };
        match input {
            Input::Move { point: position } => self.motion(point(self, *position)?),
            Input::Click {
                point: position,
                button,
                count,
            } => {
                self.motion(point(self, *position)?)?;
                let button = match button {
                    Button::Left => 1,
                    Button::Middle => 2,
                    Button::Right => 3,
                };
                for _ in 0..*count {
                    check_cancelled(cancelled)?;
                    self.check_pointer(window, geometry, *position)?;
                    self.button(button, true)?;
                    self.button(button, false)?;
                }
                Ok(())
            }
            Input::Drag { path } => {
                let (first, rest) = path.split_first().context("X11 drag path is empty")?;
                // Reject the entire drag before holding a button if any point
                // currently crosses the authorized window boundary.
                let positions: Vec<_> = path
                    .iter()
                    .map(|position| point(self, *position))
                    .collect::<Result<_>>()?;
                self.motion(positions[0])?;
                self.check_pointer(window, geometry, *first)?;
                self.button(1, true)?;
                for position in rest {
                    wait(Duration::from_millis(8), cancelled)?;
                    self.motion(self.check_pointer(window, geometry, *position)?)?;
                }
                self.button(1, false)
            }
            Input::Scroll {
                point: position,
                delta_x,
                delta_y,
            } => {
                self.motion(point(self, *position)?)?;
                for (delta, negative, positive) in [(*delta_y, 4, 5), (*delta_x, 6, 7)] {
                    let button = if delta < 0 { negative } else { positive };
                    for _ in 0..delta.unsigned_abs().min(MAX_STEPS) {
                        check_cancelled(cancelled)?;
                        self.check_pointer(window, geometry, *position)?;
                        self.button(button, true)?;
                        self.button(button, false)?;
                    }
                }
                Ok(())
            }
            Input::Keypress {
                key,
                modifiers,
                hold_ms,
            } => {
                self.check_focus(window).map_err(unsafe_target)?;
                let key = Keymap::read(&self.connection)
                    .and_then(|map| map.key(key, modifiers))
                    .map_err(keyboard_error)?;
                self.check_pressed(key.codes()).map_err(unsafe_target)?;
                self.press_key(&key, *hold_ms, cancelled)
            }
            Input::Type { text } => {
                self.check_focus(window).map_err(unsafe_target)?;
                let keymap = Keymap::read(&self.connection).map_err(keyboard_error)?;
                let keys = keymap.text(text).map_err(keyboard_error)?;
                self.check_pressed(keys.iter().flat_map(Key::codes))
                    .map_err(unsafe_target)?;
                for key in keys {
                    check_cancelled(cancelled)?;
                    self.check_focus(window)?;
                    keymap.check_unchanged(&self.connection)?;
                    self.press_key(&key, 0, cancelled)?;
                }
                Ok(())
            }
        }
    }
}

impl Backend for X11Backend {
    fn targets(&mut self) -> Result<Vec<Target>> {
        self.update_windows()?;
        let mut targets = vec![self.desktop.clone()];
        if !self.has_composite {
            return Ok(targets);
        }
        let windows = self.clients()?;
        self.windows.retain(|window, _| windows.contains(window));
        for window in windows {
            if self.viewable(window).is_err() {
                continue;
            }
            let title = self
                .read_title(window, self.atoms.title, self.atoms.utf8)
                .unwrap_or_default();
            let title = if title.is_empty() {
                self.read_title(window, AtomEnum::WM_NAME.into(), AtomEnum::STRING)
                    .unwrap_or_default()
            } else {
                title
            };
            let Ok(tracked) = self.track(window) else {
                continue;
            };
            targets.push(Target {
                id: tracked.id.clone(),
                title: if title.is_empty() {
                    "Untitled X11 window".to_owned()
                } else {
                    title
                },
                kind: TargetKind::Window,
            });
        }
        Ok(targets)
    }

    fn capture(&mut self, target: &Target) -> Result<Capture> {
        let (window, revision) = self.resolve(target)?;
        let attributes = self.viewable(window)?;
        let (geometry, drawable) = self.geometry(window, revision)?;
        let image = if target.kind == TargetKind::Window {
            self.capture_pixmap(window, &drawable, attributes.visual)?
        } else {
            self.read_pixels(
                window,
                0,
                drawable.width,
                drawable.height,
                attributes.visual,
            )?
        };
        let (_, revision) = self.resolve(target)?;
        ensure!(
            self.geometry(window, revision)?.0 == geometry,
            "X11 target changed during capture"
        );
        Ok(Capture { image, geometry })
    }

    fn accessibility(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
    ) -> Result<AccessibilityTree, Failure> {
        self.read_accessibility(target, cancelled)
    }

    fn accessibility_snapshot(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
    ) -> Result<AccessibilitySnapshot, Failure> {
        self.read_interactive_accessibility(target, cancelled)
    }

    fn invoke_accessibility(
        &mut self,
        target: &Target,
        node_index: usize,
        cancelled: &AtomicBool,
    ) -> Result<(), BackendInputFailure> {
        self.invoke_button(target, node_index, cancelled)
    }

    fn discard_accessibility_snapshot(&mut self) {
        self.semantic_snapshot = None;
    }

    fn perform(
        &mut self,
        target: &Target,
        expected: Geometry,
        input: &Input,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let target_changed =
            |error| input_error(ErrorCode::TargetChanged, Delivery::NotSent, error);
        let (window, revision) = self.resolve(target).map_err(target_changed)?;
        let geometry = self.geometry(window, revision).map_err(target_changed)?.0;
        if geometry != expected || self.viewable(window).is_err() {
            return Err(target_changed(anyhow::anyhow!(
                "X11 frame geometry or visibility changed"
            )));
        }
        if !self.has_xtest {
            return Err(input_error(
                ErrorCode::CapabilityUnavailable,
                Delivery::NotSent,
                anyhow::anyhow!("X11 server does not support XTEST"),
            ));
        }
        check_cancelled(cancelled)
            .map_err(|error| input_error(ErrorCode::Cancelled, Delivery::NotSent, error))?;
        let result = self.send(window, geometry, input, cancelled);
        if result.is_err() {
            let _ = self.release();
        }
        if cancelled.load(Ordering::Acquire) {
            return Err(input_error(
                ErrorCode::Cancelled,
                Delivery::Unknown,
                anyhow::anyhow!("X11 input was cancelled"),
            ));
        }
        result
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            pointer: self.has_xtest,
            keyboard: self.has_xtest,
            text: self.has_xtest,
            clipboard_write: false,
            // XTEST sends input to the entire display. Hit and focus checks
            // catch stale window state without making a window-only grant safe.
            window_control: false,
        }
    }

    fn clipboard_paste_supported(&self) -> bool {
        self.has_xtest
    }

    fn paste(
        &mut self,
        target: &Target,
        expected: Geometry,
        text: &str,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let target_changed =
            |error| input_error(ErrorCode::TargetChanged, Delivery::NotSent, error);
        let unsafe_target = |error| input_error(ErrorCode::TargetUnsafe, Delivery::NotSent, error);
        let unavailable =
            |error| input_error(ErrorCode::CapabilityUnavailable, Delivery::NotSent, error);
        let target_window = |backend: &mut Self| -> Result<Window> {
            let (window, revision) = backend.resolve(target)?;
            backend.viewable(window)?;
            ensure!(
                backend.geometry(window, revision)?.0 == expected,
                "X11 frame geometry changed before paste"
            );
            Ok(window)
        };
        let window = target_window(self).map_err(target_changed)?;
        if !self.has_xtest {
            return Err(unavailable(anyhow::anyhow!(
                "X11 server does not support XTEST"
            )));
        }
        let focus = self.paste_focus(window).map_err(unsafe_target)?;
        let key = Keymap::read(&self.connection)
            .and_then(|keymap| keymap.key("v", &[Modifier::Ctrl]))
            .map_err(unavailable)?;
        self.check_paste_keys(&key).map_err(unsafe_target)?;
        let selection = clipboard::Selection::prepare(self.display_name.as_deref(), text)
            .map_err(unavailable)?;
        let window = target_window(self).map_err(target_changed)?;
        if self.paste_focus(window).map_err(unsafe_target)? != focus {
            return Err(unsafe_target(anyhow::anyhow!(
                "X11 keyboard focus changed before paste"
            )));
        }
        check_cancelled(cancelled)
            .map_err(|error| input_error(ErrorCode::Cancelled, Delivery::NotSent, error))?;
        let clipboard_changed = |delivery| {
            input_error(
                ErrorCode::ClipboardChanged,
                delivery,
                anyhow::anyhow!("The X11 clipboard may have changed before paste completed."),
            )
        };
        self.clipboard = Some(
            selection
                .claim()
                .map_err(|_| clipboard_changed(Delivery::NotSent))?,
        );
        let mut validate = || -> Result<()> {
            let current = target_window(self)?;
            ensure!(current == window, "X11 target changed before paste");
            ensure!(
                self.paste_focus(window)? == focus,
                "X11 keyboard focus changed before paste"
            );
            self.check_paste_keys(&key)?;
            ensure!(
                self.clipboard
                    .as_ref()
                    .context("X11 clipboard owner is missing")?
                    .owns_selection(&self.connection)?,
                "X11 clipboard ownership changed before paste"
            );
            check_cancelled(cancelled)
        };
        if validate().is_err() {
            self.clipboard = None;
            return Err(clipboard_changed(Delivery::NotSent));
        }
        if self.press_key(&key, 0, cancelled).is_err() {
            let _ = self.release();
            return Err(clipboard_changed(Delivery::Unknown));
        }
        Ok(())
    }

    fn release(&mut self) -> Result<()> {
        self.semantic_snapshot = None;
        // Stop serving clipboard selections while paused or recovering from input errors.
        self.clipboard = None;
        let mut result = Ok(());
        for button in self.held_buttons.clone().into_iter().rev() {
            if let Err(error) = self.button(button, false) {
                result = Err(error);
            }
        }
        for key in self.held_keys.clone().into_iter().rev() {
            if let Err(error) = self.key(key, false) {
                result = Err(error);
            }
        }
        result
    }

    fn close(&mut self) -> Result<()> {
        self.release()
    }
}

impl Drop for X11Backend {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

fn check_cancelled(cancelled: &AtomicBool) -> Result<()> {
    ensure!(
        !cancelled.load(Ordering::Acquire),
        "X11 input was cancelled"
    );
    Ok(())
}

fn wait(duration: Duration, cancelled: &AtomicBool) -> Result<()> {
    let deadline = Instant::now() + duration;
    loop {
        check_cancelled(cancelled)?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(());
        }
        thread::sleep(remaining.min(Duration::from_millis(10)));
    }
}

fn input_error(code: ErrorCode, delivery: Delivery, error: anyhow::Error) -> anyhow::Error {
    BackendInputFailure {
        error: Failure::new(code, format!("{error:#}")),
        delivery,
    }
    .into()
}

fn pixels(
    bytes: &[u8],
    format: &Format,
    visual: &Visualtype,
    order: ImageOrder,
    width: u32,
    height: u32,
) -> Result<RgbaImage> {
    ensure!(
        visual.class == VisualClass::TRUE_COLOR,
        "X11 capture requires a TrueColor visual"
    );
    let bits = usize::from(format.bits_per_pixel);
    ensure!(
        matches!(bits, 8 | 16 | 24 | 32),
        "unsupported X11 pixel width"
    );
    let pad = usize::from(format.scanline_pad);
    ensure!(
        matches!(pad, 8 | 16 | 32),
        "unsupported X11 scanline alignment"
    );
    let width_bytes = usize::try_from(width)? * (bits / 8);
    let stride = width_bytes.div_ceil(pad / 8) * (pad / 8);
    ensure!(
        bytes.len() >= stride * usize::try_from(height)?,
        "incomplete X11 image"
    );

    let mut output = RgbaImage::new(width, height);
    let mut destination = output.pixels_mut();
    for row in bytes.chunks_exact(stride).take(height as usize) {
        for data in row[..width_bytes].chunks_exact(bits / 8) {
            let mut raw = [0; 4];
            let value = if order == ImageOrder::LSB_FIRST {
                raw[..data.len()].copy_from_slice(data);
                u32::from_le_bytes(raw)
            } else {
                raw[4 - data.len()..].copy_from_slice(data);
                u32::from_be_bytes(raw)
            };
            *destination
                .next()
                .context("X11 image buffer length mismatch")? = Rgba([
                component(value, visual.red_mask),
                component(value, visual.green_mask),
                component(value, visual.blue_mask),
                u8::MAX,
            ]);
        }
    }
    Ok(output)
}

fn component(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let value = u64::from((pixel & mask) >> shift);
    let maximum = u64::from(mask >> shift);
    ((value * 255 + maximum / 2) / maximum) as u8
}
