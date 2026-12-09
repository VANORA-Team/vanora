//! Wayland capture and input through user-approved XDG Desktop Portal sessions.

mod output;
mod portal;

use std::{
    env,
    ffi::OsStr,
    io::{self, Cursor, Read},
    os::fd::OwnedFd,
    process::{Command, ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use crate::protocol::computer_use::{Access, Delivery, ErrorCode, Failure, Grant, Scope};
use anyhow::{Context, Result, anyhow, bail, ensure};
use image::{ImageFormat, ImageReader, Limits, RgbaImage};
use tokio::runtime::{Builder, Runtime};
use zbus::Connection;

use self::{
    output::OutputGuard,
    portal::{InputScope, Notification, Session, Source},
};
use super::x11::keyboard::{char_keysym, keysym};
use crate::desktop::{
    Backend, BackendInputFailure, Button, Capabilities, Capture, Geometry, Input, Modifier, Point,
    Target, TargetKind,
};

const DISPLAY: &str = "wayland-portal-display";
const WINDOW: &str = "wayland-portal-window";
const GST_LAUNCH: &str = "gst-launch-1.0";
const GST_INSPECT: &str = "gst-inspect-1.0";
const GST_CHECK_TIMEOUT: Duration = Duration::from_secs(2);
const GST_INSPECT_TIMEOUT: Duration = Duration::from_secs(5);
const GST_CAPTURE_ELEMENTS: [&str; 5] = [
    "pipewiresrc",
    "videoconvert",
    "videoflip",
    "pngenc",
    "fdsink",
];
const MAX_CAPTURE_BYTES: u64 = 32 * 1024 * 1024;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);
const INPUT_SETTLE: Duration = Duration::from_millis(50);
const KEY_HOLD_RECHECK: Duration = Duration::from_millis(100);
const NO_KEYSYM: i32 = 0;
const CONTROL_LEFT: i32 = 0xffe3;
const VIDEO_DIRECTION_ENV: &str = "VANORA_COMPUTER_USE_WAYLAND_VIDEO_DIRECTION";

pub(super) struct WaylandBackend {
    runtime: Runtime,
    connection: Connection,
    session: Option<Session>,
    output_guard: Option<OutputGuard>,
    frame: Option<Geometry>,
    revision: u64,
    video_direction: &'static str,
    pointer_primed: bool,
    keyboard_needs_priming: bool,
    held_buttons: Vec<i32>,
    held_keys: Vec<i32>,
}

impl WaylandBackend {
    pub(super) fn connect() -> Result<Self> {
        let video_direction = video_direction(env::var_os(VIDEO_DIRECTION_ENV).as_deref())?;
        // Clipboard transfer requests can arrive while the helper is idle.
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()?;
        let connection = runtime
            .block_on(async {
                tokio::time::timeout(Duration::from_secs(3), Connection::session()).await
            })
            .context("Wayland portal session bus timed out")?
            .context("connect to the Wayland portal session bus")?;
        Ok(Self {
            runtime,
            connection,
            session: None,
            output_guard: None,
            frame: None,
            revision: 0,
            video_direction,
            pointer_primed: false,
            keyboard_needs_priming: false,
            held_buttons: Vec::new(),
            held_keys: Vec::new(),
        })
    }

    fn scope(grant: &Grant) -> Result<TargetKind> {
        match &grant.scope {
            Scope::Display { target_id } if target_id == DISPLAY => Ok(TargetKind::Display),
            Scope::Target { target_id }
                if target_id == WINDOW && grant.access == Access::Observe =>
            {
                Ok(TargetKind::Window)
            }
            Scope::TestDesktop => bail!("a Wayland portal requires interactive desktop consent"),
            _ => bail!("the Wayland portal requires an explicit display grant to control input"),
        }
    }

    fn session(&self, target: &Target) -> Result<&Session> {
        self.session
            .as_ref()
            .filter(|session| target == &candidate(session.source.kind))
            .context("Wayland target is outside the current portal session")
    }

    fn notify(&self, event: Notification) -> Result<()> {
        let session = self
            .session
            .as_ref()
            .context("Wayland portal session is closed")?;
        self.runtime
            .block_on(session.notify(&self.connection, event))
    }

    fn verify_output(&mut self) -> Result<()> {
        if let Some(guard) = &mut self.output_guard {
            guard.verify(&self.runtime)?;
        }
        Ok(())
    }

    fn check_output_before_input(&mut self, delivery: Delivery) -> Result<()> {
        self.verify_output()
            .map_err(|error| input_error(ErrorCode::TargetChanged, delivery, &error.to_string()))
    }

    fn motion(&self, geometry: Geometry, point: Point) -> Result<()> {
        let session = self
            .session
            .as_ref()
            .context("Wayland portal session is closed")?;
        let size = session
            .source
            .logical_size
            .context("Wayland portal did not report input coordinates")?;
        let (x, y) = portal_coordinates(geometry, size, point)?;
        self.notify(Notification::Motion { x, y })
    }

    fn position_for_gesture(
        &mut self,
        geometry: Geometry,
        point: Point,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        self.motion(geometry, point)?;
        // The portal replies before the compositor updates pointer focus for the moved position.
        wait(INPUT_SETTLE, cancelled)?;
        if !self.pointer_primed {
            // On a seat without a mouse, the first motion can only establish a virtual pointer.
            self.check_output_before_input(Delivery::Unknown)?;
            check_cancelled(cancelled)?;
            self.motion(geometry, point)?;
            self.pointer_primed = true;
        }
        Ok(())
    }

    fn button(&mut self, code: i32, pressed: bool) -> Result<()> {
        if pressed && !self.held_buttons.contains(&code) {
            self.held_buttons.push(code);
        }
        self.notify(Notification::Button { code, pressed })?;
        if !pressed {
            self.held_buttons.retain(|held| *held != code);
        }
        Ok(())
    }

    fn key(&mut self, symbol: i32, pressed: bool) -> Result<()> {
        if pressed && !self.held_keys.contains(&symbol) {
            self.held_keys.push(symbol);
        }
        self.notify(Notification::Key { symbol, pressed })?;
        if !pressed {
            self.held_keys.retain(|held| *held != symbol);
        }
        Ok(())
    }

    fn check_keyboard_output(&mut self, delivery: Delivery, cancelled: &AtomicBool) -> Result<()> {
        guard_keyboard_output(delivery, cancelled, || {
            self.check_output_before_input(delivery)
        })
    }

    fn prime_keyboard(&mut self, cancelled: &AtomicBool) -> Result<()> {
        if self.keyboard_needs_priming {
            self.check_keyboard_output(Delivery::NotSent, cancelled)?;
            // GNOME creates the virtual keyboard on the first press and discards XKB NoSymbol.
            // The seat can announce the new device before the first real keystroke.
            self.notify(Notification::Key {
                symbol: NO_KEYSYM,
                pressed: true,
            })?;
            wait(INPUT_SETTLE, cancelled).map_err(|_| {
                input_error(
                    ErrorCode::Cancelled,
                    Delivery::NotSent,
                    "Wayland input was cancelled",
                )
            })?;
            self.keyboard_needs_priming = false;
        }
        Ok(())
    }

    fn press(
        &mut self,
        symbol: i32,
        modifiers: &[i32],
        duration: Duration,
        mut delivery: Delivery,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        self.prime_keyboard(cancelled)?;
        let keys = || modifiers.iter().copied().chain(std::iter::once(symbol));
        for key in keys() {
            self.check_keyboard_output(delivery, cancelled)?;
            self.key(key, true)?;
            delivery = Delivery::Unknown;
        }
        wait_for_held_key(duration, cancelled, || {
            self.check_keyboard_output(Delivery::Unknown, cancelled)
        })?;
        // Releases still go to the virtual seat if the output configuration has changed.
        for key in keys().rev() {
            self.key(key, false)?;
        }
        Ok(())
    }

    fn send(&mut self, geometry: Geometry, input: &Input, cancelled: &AtomicBool) -> Result<()> {
        match input {
            Input::Move { point } => self.motion(geometry, *point),
            Input::Click {
                point,
                button,
                count,
            } => {
                self.position_for_gesture(geometry, *point, cancelled)?;
                let button = match button {
                    Button::Left => 0x110,
                    Button::Right => 0x111,
                    Button::Middle => 0x112,
                };
                for _ in 0..*count {
                    self.check_output_before_input(Delivery::Unknown)?;
                    check_cancelled(cancelled)?;
                    self.button(button, true)?;
                    self.button(button, false)?;
                }
                Ok(())
            }
            Input::Drag { path } => {
                let (first, rest) = path.split_first().context("Wayland drag path is empty")?;
                self.position_for_gesture(geometry, *first, cancelled)?;
                self.check_output_before_input(Delivery::Unknown)?;
                check_cancelled(cancelled)?;
                self.button(0x110, true)?;
                for point in rest {
                    wait(Duration::from_millis(8), cancelled)?;
                    self.check_output_before_input(Delivery::Unknown)?;
                    check_cancelled(cancelled)?;
                    self.motion(geometry, *point)?;
                }
                self.button(0x110, false)
            }
            Input::Scroll {
                point,
                delta_x,
                delta_y,
            } => {
                self.position_for_gesture(geometry, *point, cancelled)?;
                for (axis, steps) in [(0, *delta_y), (1, *delta_x)] {
                    if steps != 0 {
                        self.check_output_before_input(Delivery::Unknown)?;
                        check_cancelled(cancelled)?;
                        self.notify(Notification::Scroll { axis, steps })?;
                    }
                }
                Ok(())
            }
            Input::Keypress {
                key,
                modifiers,
                hold_ms,
            } => {
                let symbol = keysym(key).ok_or_else(|| {
                    input_error(
                        ErrorCode::CapabilityUnavailable,
                        Delivery::NotSent,
                        "unknown Wayland logical key",
                    )
                })? as i32;
                let mut mapped = Vec::with_capacity(modifiers.len());
                for modifier in modifiers {
                    let code = match modifier {
                        Modifier::Ctrl => CONTROL_LEFT,
                        Modifier::Shift => 0xffe1,
                        Modifier::Alt => 0xffe9,
                        Modifier::Meta => 0xffeb,
                    };
                    if code != symbol && !mapped.contains(&code) {
                        mapped.push(code);
                    }
                }
                self.press(
                    symbol,
                    &mapped,
                    Duration::from_millis(u64::from(*hold_ms)),
                    Delivery::NotSent,
                    cancelled,
                )
            }
            Input::Type { text } => {
                if text.chars().any(char::is_control) {
                    return Err(input_error(
                        ErrorCode::InvalidRequest,
                        Delivery::NotSent,
                        "literal text contains a control character",
                    ));
                }
                let mut delivery = Delivery::NotSent;
                for character in text.chars() {
                    self.press(
                        char_keysym(character) as i32,
                        &[],
                        Duration::ZERO,
                        delivery,
                        cancelled,
                    )?;
                    delivery = Delivery::Unknown;
                }
                Ok(())
            }
        }
    }

    fn clear_clipboard(&mut self) {
        if let Some(session) = self.session.as_mut() {
            self.runtime.block_on(session.clear_clipboard());
        }
    }

    fn release_held(&mut self) -> Result<()> {
        let mut result = Ok(());
        for button in self.held_buttons.clone().into_iter().rev() {
            if let Err(error) = self.button(button, false) {
                result = Err(error);
            }
        }
        for symbol in self.held_keys.clone().into_iter().rev() {
            if let Err(error) = self.key(symbol, false) {
                result = Err(error);
            }
        }
        result
    }
}

impl Backend for WaylandBackend {
    fn targets(&mut self) -> Result<Vec<Target>> {
        if let Some(session) = &self.session {
            return Ok(vec![candidate(session.source.kind)]);
        }
        let sources = self
            .runtime
            .block_on(portal::available_sources(&self.connection))?;
        Ok([TargetKind::Display, TargetKind::Window]
            .into_iter()
            .filter(|kind| sources & portal::source_bit(*kind) != 0)
            .map(candidate)
            .collect())
    }

    fn authorize(&mut self, grant: &Grant, cancelled: &AtomicBool) -> Result<()> {
        let kind = Self::scope(grant)?;
        let control = grant.access == Access::Control;
        let mut guard = if control {
            Some(
                OutputGuard::connect(&self.runtime)
                    .context("track the Wayland output configuration for control")?,
            )
        } else {
            None
        };
        // Keyboard events follow the seat's focus. Only absolute pointer events
        // name a capture stream, so a single output is needed to scope keyboard input.
        let input_scope = match &guard {
            Some(guard) if guard.has_single_output() => InputScope::PointerAndKeyboard {
                clipboard_write: grant.clipboard_write,
            },
            Some(_) => InputScope::Pointer,
            None => InputScope::Observe,
        };
        let source = self.runtime.block_on(Session::start(
            &self.connection,
            kind,
            input_scope,
            cancelled,
        ))?;
        // The portal reports absolute input coordinates in the logical space at consent time.
        if let Some(guard) = &mut guard
            && let Err(error) = guard.verify(&self.runtime)
        {
            let _ = self.runtime.block_on(source.close(&self.connection));
            return Err(error);
        }
        self.output_guard = guard;
        self.keyboard_needs_priming = source.source.capabilities().keyboard
            && env::var("XDG_CURRENT_DESKTOP").is_ok_and(|desktop| {
                desktop
                    .split(':')
                    .any(|name| name.eq_ignore_ascii_case("GNOME"))
            });
        self.session = Some(source);
        Ok(())
    }

    fn validate_grant(&mut self, _: &Grant) -> Result<()> {
        let session = self
            .session
            .as_mut()
            .context("Wayland portal session is closed")?;
        self.runtime.block_on(session.validate(&self.connection))?;
        self.verify_output()
    }

    fn capture(&mut self, target: &Target) -> Result<Capture> {
        let session = self.session(target)?;
        let fd = self.runtime.block_on(session.stream_fd(&self.connection))?;
        let image = pipewire_frame(fd, &session.source, self.video_direction)?;
        let (width, height) = image.dimensions();
        if self
            .frame
            .is_none_or(|old| (old.width, old.height) != (width, height))
        {
            self.revision += 1;
        }
        let geometry = Geometry {
            x: 0,
            y: 0,
            width,
            height,
            revision: self.revision,
        };
        self.frame = Some(geometry);
        Ok(Capture { image, geometry })
    }

    fn perform(
        &mut self,
        target: &Target,
        geometry: Geometry,
        input: &Input,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        if self.session(target).is_err() || self.frame != Some(geometry) {
            return Err(input_error(
                ErrorCode::TargetChanged,
                Delivery::NotSent,
                "Wayland portal target or frame changed",
            ));
        }
        let capabilities = self.capabilities();
        let allowed = match input {
            Input::Move { .. }
            | Input::Click { .. }
            | Input::Drag { .. }
            | Input::Scroll { .. } => capabilities.pointer,
            Input::Keypress { .. } => capabilities.keyboard,
            Input::Type { .. } => capabilities.text,
        };
        if !allowed {
            return Err(input_error(
                ErrorCode::CapabilityUnavailable,
                Delivery::NotSent,
                "Wayland portal did not grant this input device",
            ));
        }
        if cancelled.load(Ordering::Acquire) {
            return Err(input_error(
                ErrorCode::Cancelled,
                Delivery::NotSent,
                "Wayland input was cancelled",
            ));
        }
        self.check_output_before_input(Delivery::NotSent)?;
        let result = self.send(geometry, input, cancelled);
        if result.is_err() {
            let _ = self.release_held();
        }
        if cancelled.load(Ordering::Acquire) {
            let delivery = result
                .as_ref()
                .err()
                .map_or(Delivery::Unknown, input_failure_delivery);
            return Err(input_error(
                ErrorCode::Cancelled,
                delivery,
                "Wayland input was cancelled",
            ));
        }
        result
    }

    fn capabilities(&self) -> Capabilities {
        self.session
            .as_ref()
            .map_or_else(Capabilities::default, |session| {
                session.source.capabilities()
            })
    }

    fn clipboard_paste_supported(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(Session::clipboard_paste_supported)
    }

    fn paste(
        &mut self,
        target: &Target,
        geometry: Geometry,
        text: &str,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        if self.session(target).is_err() || self.frame != Some(geometry) {
            return Err(input_error(
                ErrorCode::TargetChanged,
                Delivery::NotSent,
                "Wayland portal target or frame changed",
            ));
        }
        if !self.clipboard_paste_supported() {
            return Err(input_error(
                ErrorCode::CapabilityUnavailable,
                Delivery::NotSent,
                "Wayland portal did not grant clipboard paste",
            ));
        }
        self.check_output_before_input(Delivery::NotSent)?;
        if cancelled.load(Ordering::Acquire) {
            return Err(input_error(
                ErrorCode::Cancelled,
                Delivery::NotSent,
                "Wayland paste was cancelled",
            ));
        }
        let clipboard_changed = |delivery| {
            input_error(
                ErrorCode::ClipboardChanged,
                delivery,
                "The Wayland clipboard may have changed before paste completed.",
            )
        };
        let session = self
            .session
            .as_mut()
            .context("Wayland portal session is closed")?;
        self.runtime
            .block_on(session.set_clipboard_text(text, cancelled))
            .map_err(|_| clipboard_changed(Delivery::NotSent))?;
        let pre_send = (|| -> Result<()> {
            let session = self
                .session
                .as_mut()
                .context("Wayland portal session is closed")?;
            self.runtime.block_on(session.validate(&self.connection))?;
            self.prime_keyboard(cancelled)?;
            self.check_output_before_input(Delivery::NotSent)?;
            ensure!(
                self.session(target)?.owns_clipboard() && !cancelled.load(Ordering::Acquire),
                "Wayland clipboard ownership lost or cancelled"
            );
            Ok(())
        })();
        if pre_send.is_err() {
            self.clear_clipboard();
            return Err(clipboard_changed(Delivery::NotSent));
        }
        if let Err(error) = self.press(
            char_keysym('v') as i32,
            &[CONTROL_LEFT],
            Duration::ZERO,
            Delivery::NotSent,
            cancelled,
        ) {
            self.clear_clipboard();
            let _ = self.release_held();
            return Err(clipboard_changed(input_failure_delivery(&error)));
        }
        Ok(())
    }

    fn status(&self) -> Result<Capabilities> {
        let sources = self
            .runtime
            .block_on(portal::available_sources(&self.connection))
            .context("query the Wayland ScreenCast portal")?;
        let supported =
            portal::source_bit(TargetKind::Display) | portal::source_bit(TargetKind::Window);
        ensure!(
            sources & supported != 0,
            "the Wayland ScreenCast portal offers no display or window capture sources"
        );
        self.runtime.block_on(async {
            check_gstreamer(tokio::process::Command::new(GST_LAUNCH), GST_CHECK_TIMEOUT).await?;
            check_capture_elements(
                || tokio::process::Command::new(GST_INSPECT),
                GST_INSPECT_TIMEOUT,
            )
            .await
        })?;
        Ok(self.capabilities())
    }

    fn release(&mut self) -> Result<()> {
        // Stop serving clipboard selections while paused or recovering from input errors.
        self.clear_clipboard();
        self.release_held()
    }

    fn close(&mut self) -> Result<()> {
        let released = self.release_held();
        self.frame = None;
        self.output_guard = None;
        self.pointer_primed = false;
        self.keyboard_needs_priming = false;
        if let Some(session) = self.session.take() {
            let closed = self.runtime.block_on(session.close(&self.connection));
            self.held_buttons.clear();
            self.held_keys.clear();
            released.and(closed)
        } else {
            released
        }
    }
}

impl Drop for WaylandBackend {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn candidate(kind: TargetKind) -> Target {
    let (id, title) = match kind {
        TargetKind::Display => (DISPLAY, "Choose a display in the Wayland portal"),
        TargetKind::Window => (WINDOW, "Choose a window in the Wayland portal"),
        TargetKind::Surface => unreachable!("Wayland portal sources have a known type"),
    };
    Target {
        id: id.to_owned(),
        title: title.to_owned(),
        kind,
    }
}

fn portal_coordinates(geometry: Geometry, logical: (u32, u32), point: Point) -> Result<(f64, f64)> {
    ensure!(
        point.x < geometry.width && point.y < geometry.height && logical.0 != 0 && logical.1 != 0,
        "Wayland pointer is outside the shared stream"
    );
    Ok((
        f64::from(point.x) * f64::from(logical.0) / f64::from(geometry.width),
        f64::from(point.y) * f64::from(logical.1) / f64::from(geometry.height),
    ))
}

fn video_direction(configured: Option<&OsStr>) -> Result<&'static str> {
    match configured.unwrap_or(OsStr::new("auto")) {
        value if value == "auto" => Ok("video-direction=auto"),
        value if value == "vert" => Ok("video-direction=vert"),
        _ => bail!("{VIDEO_DIRECTION_ENV} must be auto or vert"),
    }
}

async fn check_gstreamer(mut launcher: tokio::process::Command, timeout: Duration) -> Result<()> {
    // The core version option exits before scanning plugins or constructing a pipeline.
    launcher.arg("--gst-version");
    let status = tokio::time::timeout(timeout, gstreamer_status(launcher))
        .await
        .with_context(|| format!("timed out checking {GST_LAUNCH} for Wayland capture"))?
        .with_context(|| {
            format!("could not run {GST_LAUNCH} for Wayland capture. Check that it is installed and available on PATH")
        })?;
    ensure!(
        status.success(),
        "{GST_LAUNCH} failed its version check for Wayland capture ({status})"
    );
    Ok(())
}

async fn check_capture_elements(
    mut inspector: impl FnMut() -> tokio::process::Command,
    timeout: Duration,
) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    for (index, element) in GST_CAPTURE_ELEMENTS.into_iter().enumerate() {
        let mut check = inspector();
        // A cold registry scan must stay in the bounded child process.
        check.args(["--gst-disable-registry-fork", "--exists", element]);
        let status = tokio::time::timeout_at(deadline, gstreamer_status(check))
            .await
            .with_context(|| {
                format!("timed out checking GStreamer element {element} for Wayland capture")
            })?;
        let status = match status {
            // A minimal installation can still capture with the launcher alone.
            Err(error) if index == 0 && error.kind() == io::ErrorKind::NotFound => return Ok(()),
            result => result
                .with_context(|| format!("could not run {GST_INSPECT} for Wayland capture"))?,
        };
        ensure!(
            status.code() != Some(1),
            "GStreamer element {element} is missing for Wayland capture"
        );
        ensure!(
            status.success(),
            "{GST_INSPECT} failed to check {element} for Wayland capture ({status})"
        );
    }
    Ok(())
}

async fn gstreamer_status(mut command: tokio::process::Command) -> io::Result<ExitStatus> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .status()
        .await
}

fn pipewire_frame(fd: OwnedFd, source: &Source, video_direction: &str) -> Result<RgbaImage> {
    // Passing the authorized PipeWire socket as stdin keeps all other PipeWire
    // nodes outside the scope of the GStreamer process.
    let node = match source.serial {
        Some(serial) => format!("target-object={serial}"),
        None => format!("path={}", source.node),
    };
    let [pipewire, convert, orient, encode, output] = GST_CAPTURE_ELEMENTS;
    let mut child = Command::new(GST_LAUNCH)
        .args([
            "-q",
            pipewire,
            "fd=0",
            &node,
            "num-buffers=1",
            "keepalive-time=250",
            "!",
            convert,
            "!",
            "video/x-raw,format=RGBA",
            "!",
            // PipeWire exports stream transforms as GStreamer image orientation tags.
            orient,
            video_direction,
            "!",
            encode,
            "snapshot=true",
            "!",
            output,
            "fd=1",
        ])
        .stdin(Stdio::from(fd))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("start GStreamer for the authorized Wayland PipeWire stream")?;
    let stream = child.stdout.take().expect("GStreamer stdout was piped");
    let (send, receive) = mpsc::sync_channel(1);
    thread::spawn(move || {
        let _ = send.send(read_frame_png(stream));
    });
    let received = receive
        .recv_timeout(CAPTURE_TIMEOUT)
        .context("Wayland PipeWire capture timed out");
    let _ = child.kill();
    let _ = child.wait();
    let bytes = received??;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    Ok(reader
        .decode()
        .context("decode the Wayland PipeWire frame")?
        .into_rgba8())
}

fn read_frame_png(mut stream: impl Read) -> Result<Vec<u8>> {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    let mut frame = vec![0; SIGNATURE.len()];
    stream.read_exact(&mut frame).context(
        "GStreamer returned no Wayland image, verify pipewiresrc, videoflip, and pngenc",
    )?;
    ensure!(
        frame == SIGNATURE,
        "GStreamer returned a non-PNG Wayland frame"
    );

    // Read through the PNG's final chunk. A PipeWire stream may remain
    // connected while GStreamer is trying to shut down the pipeline.
    loop {
        let mut header = [0; 8];
        stream
            .read_exact(&mut header)
            .context("incomplete Wayland PNG header")?;
        let payload = u32::from_be_bytes(header[..4].try_into()?);
        let chunk_size = u64::from(payload) + 12;
        ensure!(
            frame.len() as u64 + chunk_size <= MAX_CAPTURE_BYTES,
            "Wayland image exceeds the capture limit"
        );
        frame.extend_from_slice(&header);
        let start = frame.len();
        frame.resize(start + payload as usize + 4, 0);
        stream
            .read_exact(&mut frame[start..])
            .context("incomplete Wayland PNG chunk")?;
        if &header[4..] == b"IEND" {
            ensure!(payload == 0, "Wayland PNG has an invalid final chunk");
            return Ok(frame);
        }
    }
}

fn input_error(code: ErrorCode, delivery: Delivery, text: &str) -> anyhow::Error {
    BackendInputFailure {
        error: Failure::new(code, text),
        delivery,
    }
    .into()
}

fn input_failure_delivery(error: &anyhow::Error) -> Delivery {
    error
        .downcast_ref::<BackendInputFailure>()
        .map_or(Delivery::Unknown, |failure| failure.delivery)
}

fn guard_keyboard_output(
    delivery: Delivery,
    cancelled: &AtomicBool,
    verify_output: impl FnOnce() -> Result<()>,
) -> Result<()> {
    let check_cancelled = || {
        ensure!(
            !cancelled.load(Ordering::Acquire),
            input_error(
                ErrorCode::Cancelled,
                delivery,
                "Wayland input was cancelled"
            )
        );
        Ok(())
    };
    check_cancelled()?;
    verify_output()?;
    check_cancelled()
}

fn check_cancelled(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        return Err(anyhow!("Wayland input was cancelled"));
    }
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

fn wait_for_held_key(
    duration: Duration,
    cancelled: &AtomicBool,
    mut verify_output: impl FnMut() -> Result<()>,
) -> Result<()> {
    let deadline = Instant::now() + duration;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        wait(remaining.min(KEY_HOLD_RECHECK), cancelled)?;
        if Instant::now() >= deadline {
            return Ok(());
        }
        verify_output()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, codecs::png::PngEncoder};

    #[test]
    fn key_down_rechecks_cancellation_after_output_sync() {
        for delivery in [Delivery::NotSent, Delivery::Unknown] {
            let cancelled = AtomicBool::new(false);
            let error = guard_keyboard_output(delivery, &cancelled, || {
                cancelled.store(true, Ordering::Release);
                Ok(())
            })
            .unwrap_err()
            .downcast::<BackendInputFailure>()
            .unwrap();
            assert_eq!(error.error.code, ErrorCode::Cancelled);
            assert_eq!(error.delivery, delivery);

            let error = guard_keyboard_output(delivery, &cancelled, || {
                panic!("a cancelled key-down should not wait for output synchronization")
            })
            .unwrap_err();
            assert_eq!(input_failure_delivery(&error), delivery);
        }
    }

    #[test]
    fn held_key_stops_on_a_later_grant_check() {
        let cancelled = AtomicBool::new(false);
        let mut checks = 0;
        let error = wait_for_held_key(Duration::from_secs(5), &cancelled, || {
            checks += 1;
            if checks == 1 {
                return Ok(());
            }
            Err(input_error(
                ErrorCode::TargetChanged,
                Delivery::Unknown,
                "Wayland output configuration changed",
            ))
        })
        .unwrap_err()
        .downcast::<BackendInputFailure>()
        .unwrap();
        assert_eq!(checks, 2);
        assert_eq!(error.error.code, ErrorCode::TargetChanged);
        assert_eq!(error.delivery, Delivery::Unknown);
    }

    #[test]
    fn immediate_keypress_does_not_recheck_grant_after_key_down() {
        wait_for_held_key(Duration::ZERO, &AtomicBool::new(false), || {
            panic!("an immediate keypress must not wait for an extra grant check")
        })
        .unwrap();
    }

    #[test]
    fn uses_stream_orientation_unless_the_host_requests_vertical_flip() {
        assert_eq!(video_direction(None).unwrap(), "video-direction=auto");
        assert_eq!(
            video_direction(Some(OsStr::new("auto"))).unwrap(),
            "video-direction=auto"
        );
        assert_eq!(
            video_direction(Some(OsStr::new("vert"))).unwrap(),
            "video-direction=vert"
        );
        assert!(video_direction(Some(OsStr::new("90r"))).is_err());
    }

    #[tokio::test]
    async fn wayland_capture_check_runs_the_core_version_command() {
        let mut launcher = tokio::process::Command::new("sh");
        launcher.args(["-c", "test \"$1\" = --gst-version", "gst-launch-fixture"]);
        check_gstreamer(launcher, GST_CHECK_TIMEOUT).await.unwrap();
    }

    #[tokio::test]
    async fn wayland_capture_check_reports_a_missing_or_failing_launcher() {
        let missing = check_gstreamer(
            tokio::process::Command::new("/proc/self/nonexistent-vanora-gstreamer-launcher"),
            GST_CHECK_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert!(missing.to_string().contains(GST_LAUNCH));
        assert_eq!(
            missing.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::NotFound
        );

        let unstartable =
            check_gstreamer(tokio::process::Command::new("/dev/null"), GST_CHECK_TIMEOUT)
                .await
                .unwrap_err();
        assert!(unstartable.to_string().contains(GST_LAUNCH));
        assert_eq!(
            unstartable.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::PermissionDenied
        );

        let mut failure = tokio::process::Command::new("sh");
        failure.args(["-c", "exit 9"]);
        let failure = check_gstreamer(failure, GST_CHECK_TIMEOUT)
            .await
            .unwrap_err();
        assert!(failure.to_string().contains("failed its version check"));
    }

    #[tokio::test]
    async fn wayland_capture_check_has_a_timeout() {
        let mut launcher = tokio::process::Command::new("sh");
        launcher.args(["-c", "kill -STOP $$"]);
        let timeout = check_gstreamer(launcher, Duration::from_millis(25))
            .await
            .unwrap_err();
        assert!(timeout.to_string().contains("timed out checking"));
    }

    #[tokio::test]
    async fn reports_the_missing_element_from_an_available_inspector() {
        let missing = check_capture_elements(
            || {
                let mut inspector = tokio::process::Command::new("sh");
                inspector.args([
                    "-c",
                    "test \"$1\" = --gst-disable-registry-fork && test \"$2\" = --exists || exit 2; test \"$3\" != pngenc",
                    "gst-inspect-fixture",
                ]);
                inspector
            },
            GST_INSPECT_TIMEOUT,
        )
        .await
        .unwrap_err();
        assert_eq!(
            missing.to_string(),
            "GStreamer element pngenc is missing for Wayland capture"
        );
    }

    #[tokio::test]
    async fn permits_capture_status_on_a_launcher_only_installation() {
        check_capture_elements(
            || tokio::process::Command::new("/proc/self/nonexistent-vanora-gstreamer-inspector"),
            GST_INSPECT_TIMEOUT,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn wayland_element_check_has_a_timeout() {
        let timeout = check_capture_elements(
            || {
                let mut inspector = tokio::process::Command::new("sh");
                inspector.args(["-c", "kill -STOP $$"]);
                inspector
            },
            Duration::from_millis(25),
        )
        .await
        .unwrap_err();
        assert!(
            timeout
                .to_string()
                .contains("timed out checking GStreamer element pipewiresrc")
        );
    }

    #[test]
    fn maps_pixels_into_the_wayland_streams_own_logical_coordinates() {
        let frame = Geometry {
            x: 0,
            y: 0,
            width: 2880,
            height: 1800,
            revision: 1,
        };
        assert_eq!(
            portal_coordinates(frame, (1440, 900), Point { x: 2000, y: 1100 }).unwrap(),
            (1000.0, 550.0)
        );
        assert!(portal_coordinates(frame, (1440, 900), Point { x: 2880, y: 0 }).is_err());
    }

    #[test]
    fn display_global_input_requires_explicit_display_grant() {
        let mut grant = Grant {
            desktop_session_id: "test".to_owned(),
            scope: Scope::Target {
                target_id: WINDOW.to_owned(),
            },
            access: Access::Observe,
            clipboard_write: false,
            max_image_width: 100,
            max_image_height: 100,
        };
        assert_eq!(WaylandBackend::scope(&grant).unwrap(), TargetKind::Window);
        grant.access = Access::Control;
        assert!(WaylandBackend::scope(&grant).is_err());
        grant.scope = Scope::Display {
            target_id: DISPLAY.to_owned(),
        };
        assert_eq!(WaylandBackend::scope(&grant).unwrap(), TargetKind::Display);
    }

    #[test]
    fn reads_one_pipewire_frame_without_waiting_for_stream_end() {
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&[1, 2, 3, 255], 1, 1, image::ExtendedColorType::Rgba8)
            .unwrap();
        let mut stream = bytes.as_slice().chain(std::io::repeat(0));
        assert_eq!(read_frame_png(&mut stream).unwrap(), bytes);
    }

    #[test]
    fn pipewire_frame_rejects_unbounded_png_chunks() {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend(u32::MAX.to_be_bytes());
        bytes.extend(b"IDAT");
        assert!(
            read_frame_png(bytes.as_slice())
                .unwrap_err()
                .to_string()
                .contains("capture limit")
        );
    }
}
