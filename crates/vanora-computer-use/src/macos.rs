//! Transport for the macOS ScreenCaptureKit and Quartz helper.

use std::{
    env,
    io::{BufRead, BufReader, Read, Write},
    path::PathBuf,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader, Limits};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use vanora_protocol::computer_use::{
    Access, AccessibilityTree, Delivery, ErrorCode, Failure, Grant,
};

use crate::{
    Backend, BackendInputFailure, Button, Capabilities, Capture, Geometry, Input, Point, Target,
    target_ids::TargetIds,
};

const BUNDLE_EXECUTABLE: &str = "VanoraDesktop.app/Contents/MacOS/vanora-desktop-macos";
const MAX_RECORD_BYTES: u64 = 32 * 1024 * 1024;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);
const INPUT_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) fn connect() -> Result<Box<dyn Backend>> {
    let path = match env::var_os("VANORA_MACOS_DESKTOP_HELPER") {
        Some(path) => PathBuf::from(path),
        None => env::current_exe()?
            .with_file_name("VanoraDesktop.app")
            .join("Contents/MacOS/vanora-desktop-macos"),
    };
    ensure!(
        path.is_absolute(),
        "VANORA_MACOS_DESKTOP_HELPER must be an absolute executable path"
    );
    ensure!(
        path.is_file(),
        "Install {BUNDLE_EXECUTABLE} beside Vanora or configure its absolute executable path with VANORA_MACOS_DESKTOP_HELPER"
    );
    let mut helper = Helper::spawn(&mut Command::new(path))?;
    let permissions: Permissions = helper.call(json!({"op":"probe"}), INPUT_TIMEOUT)?;
    ensure!(
        permissions.session_active != Some(false),
        "A logged-in, unlocked macOS desktop is required"
    );
    ensure!(
        permissions.screen,
        "Grant Screen Recording to the Vanora desktop helper and restart it"
    );
    Ok(Box::new(MacDesktop {
        helper,
        input_allowed: permissions.input,
        target_ids: TargetIds::default(),
    }))
}

struct MacDesktop {
    helper: Helper,
    input_allowed: bool,
    target_ids: TargetIds,
}

#[derive(Deserialize)]
struct Permissions {
    screen: bool,
    #[serde(deserialize_with = "input_permission")]
    input: bool,
    #[serde(rename = "sessionActive")]
    session_active: Option<bool>,
}

fn input_permission<'de, D>(deserializer: D) -> std::result::Result<bool, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Input {
        Boolean(bool),
        Number(u8),
    }

    match Input::deserialize(deserializer)? {
        Input::Boolean(allowed) => Ok(allowed),
        // Older helper builds boxed a C logical expression as an integer.
        Input::Number(0) => Ok(false),
        Input::Number(1) => Ok(true),
        Input::Number(_) => Err(serde::de::Error::custom("invalid macOS input permission")),
    }
}

#[derive(Deserialize)]
struct Screenshot {
    png: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
    revision: u64,
}

impl Backend for MacDesktop {
    fn validate_grant(&mut self, grant: &Grant) -> Result<()> {
        let permissions: Permissions = self.helper.call(json!({"op":"probe"}), INPUT_TIMEOUT)?;
        let session_active = permissions.session_active != Some(false);
        self.input_allowed = session_active && permissions.screen && permissions.input;
        ensure!(session_active, "The macOS desktop session ended");
        ensure!(
            permissions.screen,
            "The macOS desktop session ended or Screen Recording access was revoked"
        );
        ensure!(
            grant.access == Access::Observe || permissions.input,
            "A macOS control grant requires Accessibility and event posting access"
        );
        Ok(())
    }

    fn targets(&mut self) -> Result<Vec<Target>> {
        let targets = self.helper.call(json!({"op":"targets"}), CAPTURE_TIMEOUT)?;
        Ok(self.target_ids.refresh(targets))
    }

    fn accessibility(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
    ) -> Result<AccessibilityTree, Failure> {
        if cancelled.load(Ordering::Acquire) {
            return Err(Failure::new(
                ErrorCode::Cancelled,
                "Accessibility observation was cancelled.",
            ));
        }
        let target = self.target_ids.resolve(target).map_err(|_| {
            Failure::new(
                ErrorCode::TargetChanged,
                "The selected macOS target is no longer available.",
            )
        })?;
        self.helper
            .call(
                json!({"op":"accessibility", "target":target.id}),
                INPUT_TIMEOUT,
            )
            .map_err(|error| match error.downcast::<BackendInputFailure>() {
                Ok(failure) => failure.error,
                Err(_) => Failure::new(
                    ErrorCode::BackendUnavailable,
                    "The macOS helper did not return an accessibility observation.",
                ),
            })
    }

    fn capture(&mut self, target: &Target) -> Result<Capture> {
        let target = self.target_ids.resolve(target)?;
        let shot: Screenshot = self
            .helper
            .call(json!({"op":"capture", "target":target.id}), CAPTURE_TIMEOUT)?;
        let png = STANDARD
            .decode(shot.png)
            .context("decode desktop screenshot base64")?;
        let mut reader = ImageReader::with_format(std::io::Cursor::new(png), ImageFormat::Png);
        let mut limits = Limits::default();
        limits.max_image_width = Some(8192);
        limits.max_image_height = Some(8192);
        limits.max_alloc = Some(128 * 1024 * 1024);
        reader.limits(limits);
        let image = reader
            .decode()
            .context("decode desktop screenshot PNG")?
            .into_rgba8();
        ensure!(
            image.dimensions() == (shot.width, shot.height),
            "desktop screenshot size mismatch"
        );
        Ok(Capture {
            image,
            geometry: Geometry {
                x: shot.x,
                y: shot.y,
                width: shot.width,
                height: shot.height,
                revision: shot.revision,
            },
        })
    }

    fn perform(
        &mut self,
        target: &Target,
        geometry: Geometry,
        input: &Input,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        if cancelled.load(Ordering::Acquire) {
            return Err(cancelled_input(Delivery::NotSent));
        }
        let target = self
            .target_ids
            .resolve(target)
            .map_err(|error| BackendInputFailure {
                error: Failure::new(ErrorCode::TargetChanged, error.to_string()),
                delivery: Delivery::NotSent,
            })?;
        let target = &target;
        match input {
            Input::Move { point } => self.pointer(target, geometry, *point, "move"),
            Input::Click { point, button, count } => self.command(target, geometry, json!({
                "kind":"click", "x":point.x, "y":point.y, "button":button_name(*button), "count":count,
            })),
            Input::Drag { path } => {
                let (first, rest) = path.split_first().context("empty desktop drag path")?;
                self.pointer(target, geometry, *first, "drag_begin")?;
                let result = rest.iter().try_for_each(|point| {
                    if cancelled.load(Ordering::Acquire) {
                        return Err(cancelled_input(Delivery::Unknown));
                    }
                    self.pointer(target, geometry, *point, "drag_move")
                });
                let released = self.release();
                after_dispatch(result.and(released))
            }
            Input::Scroll { point, delta_x, delta_y } => self.command(target, geometry, json!({
                "kind":"scroll", "x":point.x, "y":point.y, "deltaX":delta_x, "deltaY":delta_y,
            })),
            Input::Keypress { key, modifiers, hold_ms } => {
                let kind = if *hold_ms == 0 { "key_press" } else { "key_down" };
                self.command(target, geometry, json!({"kind":kind, "key":key, "modifiers":modifiers}))?;
                if *hold_ms == 0 {
                    return Ok(());
                }
                let end = Instant::now() + Duration::from_millis(u64::from(*hold_ms));
                while !cancelled.load(Ordering::Acquire) {
                    let remaining = end.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    thread::sleep(remaining.min(Duration::from_millis(10)));
                }
                after_dispatch(self.release())?;
                if cancelled.load(Ordering::Acquire) {
                    return Err(cancelled_input(Delivery::Unknown));
                }
                Ok(())
            }
            Input::Type { text } => {
                let mut cursor = 0;
                let mut delivered = false;
                while cursor < text.len() {
                    if cancelled.load(Ordering::Acquire) {
                        return Err(cancelled_input(if delivered { Delivery::Unknown } else { Delivery::NotSent }));
                    }
                    let mut end = (cursor + 16).min(text.len());
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    let result = self.command(target, geometry, json!({"kind":"type", "text":&text[cursor..end]}));
                    if delivered {
                        after_dispatch(result)?;
                    } else {
                        result?;
                    }
                    delivered = true;
                    cursor = end;
                }
                Ok(())
            }
        }
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            pointer: self.input_allowed,
            keyboard: self.input_allowed,
            text: self.input_allowed,
            window_control: false,
        }
    }

    fn release(&mut self) -> Result<()> {
        self.helper.call(json!({"op":"release"}), INPUT_TIMEOUT)
    }

    fn close(&mut self) -> Result<()> {
        self.target_ids.clear();
        self.release()
    }
}

impl MacDesktop {
    fn pointer(
        &mut self,
        target: &Target,
        geometry: Geometry,
        point: Point,
        kind: &str,
    ) -> Result<()> {
        self.command(
            target,
            geometry,
            json!({"kind":kind, "x":point.x, "y":point.y}),
        )
    }

    fn command(&mut self, target: &Target, geometry: Geometry, input: Value) -> Result<()> {
        self.helper.call(
            json!({"op":"input", "target":target.id, "revision":geometry.revision, "input":input}),
            INPUT_TIMEOUT,
        )
    }
}

fn button_name(button: Button) -> &'static str {
    match button {
        Button::Left => "left",
        Button::Right => "right",
        Button::Middle => "middle",
    }
}

fn cancelled_input(delivery: Delivery) -> anyhow::Error {
    BackendInputFailure {
        error: Failure::new(ErrorCode::Cancelled, "Desktop input was cancelled."),
        delivery,
    }
    .into()
}

fn after_dispatch(result: Result<()>) -> Result<()> {
    result.map_err(|error| match error.downcast::<BackendInputFailure>() {
        Ok(failure) => BackendInputFailure {
            error: failure.error,
            delivery: Delivery::Unknown,
        }
        .into(),
        Err(error) => error,
    })
}

#[derive(Deserialize)]
struct AppError {
    code: ErrorCode,
    message: String,
    delivery: Delivery,
}

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Response {
    Success { result: Value },
    Failure { error: AppError },
}

struct Helper {
    child: Child,
    stdin: Option<ChildStdin>,
    replies: mpsc::Receiver<Result<Vec<u8>>>,
}

impl Helper {
    fn spawn(command: &mut Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("launch the macOS desktop helper (macOS 14 or newer)")?;
        let stdin = child.stdin.take();
        let mut stdout = BufReader::new(
            child
                .stdout
                .take()
                .context("desktop helper stdout unavailable")?,
        );
        let (send, replies) = mpsc::sync_channel(1);
        thread::spawn(move || {
            loop {
                let mut record = Vec::new();
                let result = (&mut stdout)
                    .take(MAX_RECORD_BYTES + 1)
                    .read_until(b'\n', &mut record)
                    .map_err(anyhow::Error::from);
                match result {
                    Ok(0) => break,
                    Ok(length)
                        if length as u64 > MAX_RECORD_BYTES || record.last() != Some(&b'\n') =>
                    {
                        let _ = send.send(Err(anyhow!(
                            "macOS desktop helper returned an oversized or incomplete record"
                        )));
                        break;
                    }
                    Ok(_) => {
                        if send.send(Ok(record)).is_err() {
                            break;
                        }
                    }
                    Err(error) => {
                        let _ = send.send(Err(error));
                        break;
                    }
                }
            }
        });
        Ok(Self {
            child,
            stdin,
            replies,
        })
    }

    fn call<T: DeserializeOwned>(&mut self, value: Value, timeout: Duration) -> Result<T> {
        let mut request = serde_json::to_vec(&value)?;
        request.push(b'\n');
        self.stdin
            .as_mut()
            .context("macOS desktop helper connection is closed")?
            .write_all(&request)?;
        let response = self
            .replies
            .recv_timeout(timeout)
            .context("macOS desktop helper reply unavailable")
            .and_then(|record| record)
            .and_then(|record| {
                serde_json::from_slice(&record).context("decode macOS desktop helper response")
            });
        match response {
            Ok(Response::Success { result }) => serde_json::from_value(result)
                .context("decode macOS desktop helper result")
                .inspect_err(|_| {
                    self.stdin.take();
                }),
            Ok(Response::Failure { error }) => Err(BackendInputFailure {
                error: Failure::new(error.code, error.message),
                delivery: error.delivery,
            }
            .into()),
            Err(error) => {
                // A late or malformed reply cannot be attributed to the next request.
                self.stdin.take();
                Err(error)
            }
        }
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        self.stdin.take();
        // EOF runs the helper's release path before it exits.
        let end = Instant::now() + Duration::from_millis(300);
        while Instant::now() < end {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use vanora_protocol::computer_use::{Scope, TargetKind};

    #[test]
    fn accessibility_uses_the_native_id_of_the_selected_window() -> Result<()> {
        let mut desktop = MacDesktop {
            helper: Helper::spawn(Command::new("/bin/sh").args([
                "-eu",
                "-c",
                r#"
IFS= read -r request
test "$request" = '{"op":"accessibility","target":"window:39:10:0.000000"}'
printf '%s\n' '{"result":{"nodes":[{"depth":0,"role":"AXWindow","label":"fixture"}],"truncated":false}}'
"#,
            ]))?,
            input_allowed: false,
            target_ids: TargetIds::default(),
        };
        let native = Target {
            id: "window:39:10:0.000000".into(),
            title: "fixture".into(),
            kind: TargetKind::Window,
        };
        let target = desktop.target_ids.refresh(vec![native.clone()]).remove(0);
        assert_ne!(target.id, native.id);
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            desktop.accessibility(&native, &cancelled).unwrap_err().code,
            ErrorCode::TargetChanged
        );
        let tree = desktop.accessibility(&target, &cancelled)?;
        assert_eq!(tree.nodes[0].role, "AXWindow");
        assert_eq!(tree.nodes[0].label.as_deref(), Some("fixture"));
        Ok(())
    }

    #[test]
    fn probe_rechecks_screen_and_input_permissions() -> Result<()> {
        let mut desktop = MacDesktop {
            helper: Helper::spawn(Command::new("/bin/sh").args([
                "-eu",
                "-c",
                r#"
for response in '{"screen":true,"input":1}' '{"screen":true,"input":false,"sessionActive":true}' \
                '{"screen":true,"input":0}' '{"screen":false,"input":false,"sessionActive":true}' \
                '{"screen":false,"input":false,"sessionActive":false}'; do
    IFS= read -r request
    test "$request" = '{"op":"probe"}'
    printf '{"result":%s}\n' "$response"
done
"#,
            ]))?,
            input_allowed: true,
            target_ids: TargetIds::default(),
        };
        let mut grant = Grant {
            desktop_session_id: "test".into(),
            scope: Scope::TestDesktop,
            access: Access::Control,
            max_image_width: 100,
            max_image_height: 100,
        };

        desktop.validate_grant(&grant)?;
        assert!(desktop.capabilities().keyboard);
        let error = desktop.validate_grant(&grant).unwrap_err();
        assert!(error.to_string().contains("Accessibility"));
        assert!(!desktop.capabilities().keyboard);

        grant.access = Access::Observe;
        desktop.validate_grant(&grant)?;
        let error = desktop.validate_grant(&grant).unwrap_err();
        assert!(error.to_string().contains("Screen Recording"));
        let error = desktop.validate_grant(&grant).unwrap_err();
        assert_eq!(error.to_string(), "The macOS desktop session ended");
        Ok(())
    }

    struct Fixture(Child);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "requires an interactive macOS desktop, an authorized helper, and the native smoke fixture"]
    fn native_desktop() -> Result<()> {
        let program = env::var_os("VANORA_MACOS_DESKTOP_FIXTURE")
            .context("run src/macos/smoke.sh to build the native fixture")?;
        let title = format!("Vanora desktop smoke {}", uuid::Uuid::new_v4());
        let mut fixture = Fixture(
            Command::new(program)
                .arg(&title)
                .stdout(Stdio::piped())
                .spawn()?,
        );
        let stdout = fixture
            .0
            .stdout
            .take()
            .context("fixture stdout unavailable")?;
        let (events, receive) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if events.send(line).is_err() {
                    break;
                }
            }
        });
        let await_event = |expected: &str| -> Result<()> {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let event = receive
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .with_context(|| format!("fixture did not receive {expected}"))?;
                if event == expected {
                    return Ok(());
                }
            }
        };
        await_event("ready")?;

        let mut backend = connect()?;
        ensure!(
            backend.capabilities().keyboard,
            "grant macOS Accessibility before running this test"
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        let target = loop {
            if let Some(target) = backend
                .targets()?
                .into_iter()
                .find(|target| target.title == title)
            {
                break target;
            }
            ensure!(
                Instant::now() < deadline,
                "fixture window was not visible to ScreenCaptureKit"
            );
            thread::sleep(Duration::from_millis(50));
        };

        let cancelled = AtomicBool::new(false);
        let accessibility = backend.accessibility(&target, &cancelled)?;
        ensure!(
            accessibility.nodes.iter().any(|node| {
                node.label.as_deref() == Some("Vanora accessibility fixture")
                    || node.text.as_deref() == Some("Vanora accessibility fixture")
            }),
            "the accessibility snapshot did not include the fixture's visible label"
        );
        ensure!(
            !serde_json::to_string(&accessibility)?.contains("private-ax-fixture-value"),
            "the accessibility snapshot included the secure fixture value"
        );
        let initial = backend.capture(&target)?;
        let center = Point {
            x: initial.geometry.width / 2,
            y: initial.geometry.height / 2,
        };
        let [red, green, _, _] = initial.image.get_pixel(center.x, center.y).0;
        ensure!(
            red > green.saturating_add(60),
            "initial screenshot did not contain the red fixture view"
        );
        backend.perform(
            &target,
            initial.geometry,
            &Input::Click {
                point: center,
                button: Button::Left,
                count: 1,
            },
            &cancelled,
        )?;
        await_event("click")?;
        await_event("release")?;

        let deadline = Instant::now() + Duration::from_secs(5);
        let updated = loop {
            let updated = backend.capture(&target)?;
            let [red, green, _, _] = updated.image.get_pixel(center.x, center.y).0;
            if green > red.saturating_add(60) {
                break updated;
            }
            ensure!(
                Instant::now() < deadline,
                "fixture did not repaint after click"
            );
            thread::sleep(Duration::from_millis(40));
        };

        let actions = [
            (
                Input::Keypress {
                    key: "ArrowDown".into(),
                    modifiers: Vec::new(),
                    hold_ms: 0,
                },
                "arrow",
            ),
            (
                Input::Type {
                    text: "视觉".into(),
                },
                "text",
            ),
            (
                Input::Scroll {
                    point: center,
                    delta_x: 0,
                    delta_y: 1,
                },
                "scroll",
            ),
            (
                Input::Drag {
                    path: vec![
                        center,
                        Point {
                            x: center.x + 16,
                            y: center.y,
                        },
                    ],
                },
                "drag",
            ),
        ];
        for (input, expected) in actions {
            backend.perform(&target, updated.geometry, &input, &cancelled)?;
            await_event(expected)?;
        }
        await_event("release")?;
        backend.release()?;
        Ok(())
    }
}
