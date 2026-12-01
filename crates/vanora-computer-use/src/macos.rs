//! Transport for the macOS ScreenCaptureKit and Quartz helper.

use std::{
    env,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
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
    Access, AccessibilityTree, Delivery, ErrorCode, Failure, Grant, Scope, TargetKind,
};

use crate::{
    AccessibilitySnapshot, Backend, BackendInputFailure, Button, Capabilities, Capture, Geometry,
    Input, Point, Target, target_ids::TargetIds,
};

const LEGACY_BUNDLE_EXECUTABLE: &str = "VanoraDesktop.app/Contents/MacOS/vanora-desktop-macos";
const REQUIRES_UNLOCKED_DESKTOP: &str = "A logged-in, unlocked macOS desktop is required";
const MAX_RECORD_BYTES: u64 = 32 * 1024 * 1024;
const CAPTURE_TIMEOUT: Duration = Duration::from_secs(15);
const INPUT_TIMEOUT: Duration = Duration::from_secs(3);
const NATIVE_SELECTION_TIMEOUT: Duration = Duration::from_secs(115);
const NATIVE_SELECTION_POLL: Duration = Duration::from_millis(25);

pub(crate) fn connect() -> Result<Box<dyn Backend>> {
    let path = if let Some(path) = env::var_os("VANORA_MACOS_DESKTOP_HELPER") {
        let path = PathBuf::from(path);
        ensure!(
            path.is_absolute(),
            "VANORA_MACOS_DESKTOP_HELPER must be an absolute executable path"
        );
        ensure!(
            path.is_file(),
            "VANORA_MACOS_DESKTOP_HELPER does not point to a file at {}",
            path.display()
        );
        path
    } else {
        // A PATH symlink can live outside the app that owns the helper.
        let executable = env::current_exe()?
            .canonicalize()
            .context("resolve the installed Vanora executable")?;
        let path = installed_helper(&executable);
        ensure!(
            path.is_file(),
            "Install the complete Vanora.app to use its Contents/MacOS/vanora-computer-use helper, or set VANORA_MACOS_DESKTOP_HELPER to the helper's absolute executable path."
        );
        path
    };
    Ok(Box::new(MacDesktop::from_helper(Helper::spawn(
        &mut Command::new(path),
    )?)?))
}

fn installed_helper(executable: &Path) -> PathBuf {
    if executable.ends_with("Contents/MacOS/vanora")
        && let Some(bundle) = executable.ancestors().nth(3)
        && bundle
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
    {
        return executable.with_file_name("vanora-computer-use");
    }
    // Standalone installations shipped the helper beside the CLI.
    executable.with_file_name(LEGACY_BUNDLE_EXECUTABLE)
}

struct MacDesktop {
    helper: Helper,
    input_allowed: bool,
    accessibility_actions: bool,
    clipboard_paste: bool,
    clipboard_write: bool,
    target_ids: TargetIds,
    scoped_target: Option<ScopedTarget>,
    native_picker: bool,
    native_target: Option<Target>,
}

struct ScopedTarget {
    id: String,
    native_id: String,
    kind: TargetKind,
}

#[derive(Deserialize)]
struct Permissions {
    screen: bool,
    #[serde(deserialize_with = "input_permission")]
    input: bool,
    #[serde(rename = "sessionActive")]
    session_active: Option<bool>,
    #[serde(default, rename = "accessibilityActions")]
    accessibility_actions: bool,
    #[serde(default, rename = "clipboardPaste")]
    clipboard_paste: bool,
    #[serde(rename = "windowPresent")]
    window_present: Option<bool>,
    #[serde(rename = "displayPresent")]
    display_present: Option<bool>,
    #[serde(default, rename = "nativePicker")]
    native_picker: bool,
    #[serde(default, rename = "nativeActive")]
    native_active: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct InteractiveObservation {
    tree: AccessibilityTree,
    invokable_nodes: Vec<usize>,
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
    fn supports_native_selection(&self, access: Access) -> bool {
        self.native_picker && access == Access::Observe && self.native_target.is_none()
    }

    fn select_native_target(
        &mut self,
        access: Access,
        cancelled: &AtomicBool,
    ) -> Result<Target, Failure> {
        if self.native_target.is_some() {
            return Err(Failure::new(
                ErrorCode::DesktopBusy,
                "A macOS source is already shared.",
            ));
        }
        if !self.supports_native_selection(access) {
            return Err(Failure::new(
                ErrorCode::CapabilityUnavailable,
                "The macOS system picker is available only for observation in a supported graphical session.",
            ));
        }
        self.helper.select_native(cancelled).map_err(|error| {
            match error.downcast::<Failure>() {
                Ok(failure) => failure,
                Err(error) => match error.downcast::<BackendInputFailure>() {
                    Ok(failure) => failure.error,
                    Err(_) => Failure::new(
                        ErrorCode::BackendUnavailable,
                        "The macOS desktop helper did not confirm the native source selection.",
                    ),
                },
            }
        })?;
        // No native window or display identifier is exposed for the picker-owned stream.
        self.target_ids.clear();
        self.scoped_target = None;
        self.clipboard_write = false;
        let target = self
            .target_ids
            .refresh(vec![Target {
                id: "native-surface".into(),
                title: "Selected macOS source".into(),
                kind: TargetKind::Surface,
            }])
            .remove(0);
        self.native_target = Some(target.clone());
        Ok(target)
    }

    fn validate_grant(&mut self, grant: &Grant) -> Result<()> {
        self.clipboard_write = false;
        if let Some(target) = &self.native_target {
            ensure!(
                grant.access == Access::Observe
                    && !grant.clipboard_write
                    && matches!(&grant.scope, Scope::Target { target_id } if *target_id == target.id),
                "The grant does not match the selected macOS source"
            );
            let permissions: Permissions =
                self.helper.call(json!({"op":"probe"}), INPUT_TIMEOUT)?;
            ensure!(
                permissions.session_active == Some(true),
                "The macOS desktop session ended"
            );
            ensure!(
                permissions.native_active,
                "The selected macOS source is no longer shared"
            );
            return Ok(());
        }
        let mut probe = json!({"op":"probe"});
        let scoped = match &grant.scope {
            Scope::Target { target_id } => {
                Some((target_id, TargetKind::Window, "window:", "windowTarget"))
            }
            Scope::Display { target_id } => {
                Some((target_id, TargetKind::Display, "display:", "displayTarget"))
            }
            Scope::TestDesktop => None,
        };
        if let Some((target_id, kind, native_prefix, probe_field)) = scoped {
            if self
                .scoped_target
                .as_ref()
                .is_none_or(|target| target.id != *target_id || target.kind != kind)
            {
                let native = self.target_ids.resolve(&Target {
                    id: target_id.clone(),
                    title: String::new(),
                    kind,
                })?;
                ensure!(
                    native.id.starts_with(native_prefix),
                    "The selected macOS source does not match the authorized scope"
                );
                self.scoped_target = Some(ScopedTarget {
                    id: target_id.clone(),
                    native_id: native.id,
                    kind,
                });
            }
            if let Some(target) = &self.scoped_target {
                probe[probe_field] = json!(target.native_id);
            }
        } else {
            self.scoped_target = None;
        }
        let permissions: Permissions = self.helper.call(probe, INPUT_TIMEOUT)?;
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
        ensure!(
            permissions.window_present != Some(false),
            "The selected macOS window closed"
        );
        ensure!(
            permissions.display_present != Some(false),
            "The selected macOS display disconnected"
        );
        self.clipboard_write = grant.clipboard_write
            && grant.access == Access::Control
            && self.clipboard_paste_supported();
        Ok(())
    }

    fn targets(&mut self) -> Result<Vec<Target>> {
        if let Some(target) = &self.native_target {
            return Ok(vec![target.clone()]);
        }
        let targets = self
            .helper
            .call::<Vec<Target>>(json!({"op":"targets"}), CAPTURE_TIMEOUT)?;
        if let Some(scoped) = &self.scoped_target {
            // Keep the authorized mapping while a source is temporarily absent from the picker.
            return Ok(targets
                .into_iter()
                .filter(|target| target.kind == scoped.kind && target.id == scoped.native_id)
                .map(|mut target| {
                    target.id.clone_from(&scoped.id);
                    target
                })
                .collect());
        }
        Ok(self.target_ids.refresh(targets))
    }

    fn accessibility(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
    ) -> Result<AccessibilityTree, Failure> {
        self.read_accessibility(target, cancelled, "accessibility")
    }

    fn accessibility_snapshot(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
    ) -> Result<AccessibilitySnapshot, Failure> {
        if !self.accessibility_actions || !self.input_allowed {
            return self
                .accessibility(target, cancelled)
                .map(|tree| AccessibilitySnapshot {
                    tree,
                    invokable_nodes: Vec::new(),
                });
        }
        let observation: InteractiveObservation =
            self.read_accessibility(target, cancelled, "accessibility_snapshot")?;
        Ok(AccessibilitySnapshot {
            tree: observation.tree,
            invokable_nodes: observation.invokable_nodes,
        })
    }

    fn invoke_accessibility(
        &mut self,
        target: &Target,
        node_index: usize,
        cancelled: &AtomicBool,
    ) -> Result<(), BackendInputFailure> {
        if cancelled.load(Ordering::Acquire) {
            return Err(accessibility_cancelled(Delivery::NotSent));
        }
        if target.kind == TargetKind::Surface
            || self.native_target.is_some()
            || !self.accessibility_actions
            || !self.input_allowed
        {
            return Err(BackendInputFailure {
                error: Failure::new(
                    ErrorCode::CapabilityUnavailable,
                    "The macOS desktop helper has no accessibility input capability.",
                ),
                delivery: Delivery::NotSent,
            });
        }
        let target = self
            .target_ids
            .resolve(target)
            .map_err(|_| BackendInputFailure {
                error: Failure::new(
                    ErrorCode::TargetChanged,
                    "The selected macOS target is no longer available.",
                ),
                delivery: Delivery::NotSent,
            })?;
        let result = self
            .helper
            .call(
                json!({"op":"invoke_accessibility", "target":target.id, "nodeIndex":node_index}),
                INPUT_TIMEOUT,
            )
            .map_err(|error| {
                error
                    .downcast::<BackendInputFailure>()
                    .unwrap_or_else(|_| BackendInputFailure {
                        error: Failure::new(
                            ErrorCode::DeliveryUnknown,
                            "The macOS helper did not confirm the accessibility action.",
                        ),
                        delivery: Delivery::Unknown,
                    })
            });
        if cancelled.load(Ordering::Acquire) {
            let delivery = match &result {
                Err(failure) if failure.delivery == Delivery::NotSent => Delivery::NotSent,
                _ => Delivery::Unknown,
            };
            return Err(accessibility_cancelled(delivery));
        }
        result
    }

    fn discard_accessibility_snapshot(&mut self) {
        if self.native_target.is_none() && self.accessibility_actions {
            let _ = self
                .helper
                .call::<()>(json!({"op":"discard_accessibility"}), INPUT_TIMEOUT);
        }
    }

    fn capture(&mut self, target: &Target) -> Result<Capture> {
        let shot: Screenshot = if let Some(selected) = &self.native_target {
            ensure!(
                target.id == selected.id && target.kind == TargetKind::Surface,
                "The selected macOS source does not match the capture target"
            );
            let shot: Screenshot = self
                .helper
                .call(json!({"op":"captureNative"}), CAPTURE_TIMEOUT)?;
            ensure!(
                (shot.x, shot.y) == (0, 0),
                "The native capture has an invalid origin"
            );
            shot
        } else {
            ensure!(
                target.kind != TargetKind::Surface,
                "The native macOS source is closed"
            );
            let target = self.target_ids.resolve(target)?;
            self.helper
                .call(json!({"op":"capture", "target":target.id}), CAPTURE_TIMEOUT)?
        };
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
        if target.kind == TargetKind::Surface || self.native_target.is_some() {
            return Err(BackendInputFailure {
                error: Failure::new(
                    ErrorCode::CapabilityUnavailable,
                    "The macOS system picker only grants observation.",
                ),
                delivery: Delivery::NotSent,
            }
            .into());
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
        if self.native_target.is_some() {
            return Capabilities::default();
        }
        Capabilities {
            pointer: self.input_allowed,
            keyboard: self.input_allowed,
            text: self.input_allowed,
            window_control: false,
            clipboard_write: false,
        }
    }

    fn clipboard_paste_supported(&self) -> bool {
        self.native_target.is_none() && self.input_allowed && self.clipboard_paste
    }

    fn paste(
        &mut self,
        target: &Target,
        geometry: Geometry,
        text: &str,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        if cancelled.load(Ordering::Acquire) {
            return Err(cancelled_input(Delivery::NotSent));
        }
        if target.kind == TargetKind::Surface
            || self.native_target.is_some()
            || !self.clipboard_write
        {
            return Err(BackendInputFailure {
                error: Failure::new(
                    ErrorCode::PermissionDenied,
                    "The macOS desktop grant does not permit clipboard writes.",
                ),
                delivery: Delivery::NotSent,
            }
            .into());
        }
        let target = self
            .target_ids
            .resolve(target)
            .map_err(|error| BackendInputFailure {
                error: Failure::new(ErrorCode::TargetChanged, error.to_string()),
                delivery: Delivery::NotSent,
            })?;
        match self.command(
            &target,
            geometry,
            json!({"kind":"paste", "clipboardWrite":true, "text":text}),
        ) {
            Ok(()) if !cancelled.load(Ordering::Acquire) => Ok(()),
            Err(error) if error.is::<BackendInputFailure>() => Err(error),
            _ => Err(BackendInputFailure {
                error: Failure::new(
                    ErrorCode::ClipboardChanged,
                    "The clipboard may have changed. The macOS helper did not confirm paste delivery.",
                ),
                delivery: Delivery::Unknown,
            }
            .into()),
        }
    }

    fn release(&mut self) -> Result<()> {
        if self.native_target.is_some() {
            return Ok(());
        }
        self.helper.call(json!({"op":"release"}), INPUT_TIMEOUT)
    }

    fn close(&mut self) -> Result<()> {
        self.clipboard_write = false;
        self.target_ids.clear();
        self.scoped_target = None;
        if self.native_target.is_some() {
            let _ = self
                .helper
                .call::<()>(json!({"op":"closeNative"}), INPUT_TIMEOUT);
            // ScreenCaptureKit stops the stream asynchronously. Reaping its owner ends the grant.
            self.helper
                .shutdown()
                .context("reap the macOS native selection helper")?;
            self.native_target = None;
            Ok(())
        } else {
            self.release()
        }
    }
}

impl MacDesktop {
    fn from_helper(mut helper: Helper) -> Result<Self> {
        let permissions: Permissions = helper.call(json!({"op":"probe"}), INPUT_TIMEOUT)?;
        ensure!(
            permissions.session_active != Some(false),
            REQUIRES_UNLOCKED_DESKTOP
        );
        ensure!(
            permissions.screen || permissions.native_picker,
            "Grant Screen Recording to Vanora and restart the computer-use session"
        );
        Ok(Self {
            helper,
            input_allowed: permissions.screen && permissions.input,
            accessibility_actions: permissions.accessibility_actions,
            clipboard_paste: permissions.clipboard_paste,
            clipboard_write: false,
            target_ids: TargetIds::default(),
            scoped_target: None,
            native_picker: permissions.native_picker,
            native_target: None,
        })
    }

    fn read_accessibility<T: DeserializeOwned>(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
        operation: &str,
    ) -> Result<T, Failure> {
        if cancelled.load(Ordering::Acquire) {
            return Err(accessibility_cancelled(Delivery::NotSent).error);
        }
        if target.kind == TargetKind::Surface || self.native_target.is_some() {
            return Err(Failure::new(
                ErrorCode::CapabilityUnavailable,
                "The macOS system picker does not grant access to accessibility data.",
            ));
        }
        let target = self.target_ids.resolve(target).map_err(|_| {
            Failure::new(
                ErrorCode::TargetChanged,
                "The selected macOS target is no longer available.",
            )
        })?;
        let result = self
            .helper
            .call(json!({"op":operation, "target":target.id}), INPUT_TIMEOUT)
            .map_err(|error| match error.downcast::<BackendInputFailure>() {
                Ok(failure) => failure.error,
                Err(_) => Failure::new(
                    ErrorCode::BackendUnavailable,
                    "The macOS helper did not return an accessibility observation.",
                ),
            });
        if cancelled.load(Ordering::Acquire) {
            return Err(accessibility_cancelled(Delivery::NotSent).error);
        }
        result
    }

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

fn accessibility_cancelled(delivery: Delivery) -> BackendInputFailure {
    BackendInputFailure {
        error: Failure::new(
            ErrorCode::Cancelled,
            "The macOS accessibility operation was cancelled.",
        ),
        delivery,
    }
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
        self.send_request(value)?;
        let response = self
            .replies
            .recv_timeout(timeout)
            .context("macOS desktop helper reply unavailable")
            .and_then(|record| record);
        self.decode_response(response)
    }

    fn select_native(&mut self, cancelled: &AtomicBool) -> Result<()> {
        self.check_selection_cancelled(cancelled)?;
        self.send_request(json!({"op":"selectNative"}))?;
        let deadline = Instant::now() + NATIVE_SELECTION_TIMEOUT;
        let response = loop {
            self.check_selection_cancelled(cancelled)?;
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                self.shutdown()?;
                return Err(Failure::new(
                    ErrorCode::Cancelled,
                    "The macOS source selection timed out.",
                )
                .into());
            }
            match self
                .replies
                .recv_timeout(remaining.min(NATIVE_SELECTION_POLL))
            {
                Ok(response) => break response,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(error) => break Err(error.into()),
            }
        };
        self.check_selection_cancelled(cancelled)?;
        let selected = self.decode_response(response);
        self.check_selection_cancelled(cancelled)?;
        selected
    }

    fn check_selection_cancelled(&mut self, cancelled: &AtomicBool) -> Result<()> {
        if cancelled.load(Ordering::Acquire) {
            self.shutdown()?;
            return Err(Failure::new(
                ErrorCode::Cancelled,
                "The macOS source selection was cancelled.",
            )
            .into());
        }
        Ok(())
    }

    fn send_request(&mut self, value: Value) -> Result<()> {
        let mut request = serde_json::to_vec(&value)?;
        request.push(b'\n');
        self.stdin
            .as_mut()
            .context("macOS desktop helper connection is closed")?
            .write_all(&request)?;
        Ok(())
    }

    fn decode_response<T: DeserializeOwned>(&mut self, reply: Result<Vec<u8>>) -> Result<T> {
        let response = reply.and_then(|record| {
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

    fn shutdown(&mut self) -> std::io::Result<()> {
        self.stdin.take();
        // EOF runs the helper's release path before it exits.
        let end = Instant::now() + Duration::from_millis(300);
        while Instant::now() < end {
            if let Ok(Some(_)) = self.child.try_wait() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        self.child.wait().map(|_| ())
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

#[cfg(all(test, target_os = "macos"))]
mod tests {
    use super::*;
    use crate::DesktopSession;
    use vanora_protocol::computer_use::{
        ActResult, Action, ActionOutcome, Crop, Frame, Modifier, Observation, Reply, Request,
        SessionState, TypeMethod,
    };

    #[test]
    fn helper_location_follows_the_installed_cli_layout() {
        let bundle = Path::new("/Applications/Vanora (beta).app");
        assert_eq!(
            installed_helper(&bundle.join("Contents/MacOS/vanora")),
            bundle.join("Contents/MacOS/vanora-computer-use")
        );
        for executable in [
            "/opt/vanora/bin/vanora",
            "/opt/Contents/MacOS/vanora",
            "/opt/Other.app/Contents/MacOS/other",
        ] {
            let executable = Path::new(executable);
            assert_eq!(
                installed_helper(executable),
                executable.with_file_name(LEGACY_BUNDLE_EXECUTABLE)
            );
        }
    }

    #[test]
    fn native_picker_without_screen_recording_uses_only_its_opaque_capture() -> Result<()> {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1).write_to(&mut png, ImageFormat::Png)?;
        let png = STANDARD.encode(png.into_inner());
        let helper = Helper::spawn(Command::new("/bin/sh").args([
            "-eu", "-c", r#"
expect() {
    IFS= read -r request
    test "$request" = "$1"
    printf '%s\n' "$2"
}
expect '{"op":"probe"}' '{"result":{"screen":false,"input":true,"sessionActive":true,"nativePicker":true}}'
expect '{"op":"probe"}' '{"result":{"screen":false,"input":true,"sessionActive":true}}'
expect '{"op":"selectNative"}' '{"result":null}'
expect '{"op":"probe"}' '{"result":{"screen":false,"input":true,"sessionActive":true,"nativeActive":true}}'
IFS= read -r request
test "$request" = '{"op":"captureNative"}'
printf '{"result":{"png":"%s","x":0,"y":0,"width":1,"height":1,"revision":8}}\n' "$1"
expect '{"op":"probe"}' '{"result":{"screen":false,"input":true,"sessionActive":true}}'
expect '{"op":"closeNative"}' '{"result":null}'
"#,
            "fixture", &png,
        ]))?;
        let mut backend = MacDesktop::from_helper(helper)?;
        assert_eq!(backend.status()?, Capabilities::default());
        assert!(backend.supports_native_selection(Access::Observe));
        assert!(!backend.supports_native_selection(Access::Control));
        let mut grant = Grant {
            desktop_session_id: "native-fixture".into(),
            scope: Scope::TestDesktop,
            access: Access::Observe,
            clipboard_write: false,
            max_image_width: 100,
            max_image_height: 100,
        };
        assert!(
            backend
                .validate_grant(&grant)
                .unwrap_err()
                .to_string()
                .contains("Screen Recording")
        );
        let cancelled = AtomicBool::new(false);
        assert_eq!(
            backend
                .select_native_target(Access::Control, &cancelled)
                .unwrap_err()
                .code,
            ErrorCode::CapabilityUnavailable,
        );
        let picked = backend.select_native_target(Access::Observe, &cancelled)?;
        assert_eq!(picked.kind, TargetKind::Surface);
        assert_ne!(picked.id, "native-surface");
        assert_eq!(backend.targets()?.as_slice(), std::slice::from_ref(&picked));
        assert_eq!(backend.capabilities(), Capabilities::default());
        assert!(!backend.clipboard_paste_supported());
        assert!(backend.validate_grant(&grant).is_err());
        let unrelated = Target {
            id: "different".into(),
            ..picked.clone()
        };
        assert!(backend.capture(&unrelated).is_err());
        assert_eq!(
            backend.accessibility(&picked, &cancelled).unwrap_err().code,
            ErrorCode::CapabilityUnavailable
        );
        grant.scope = Scope::Target {
            target_id: picked.id.clone(),
        };
        for (access, clipboard) in [(Access::Control, false), (Access::Observe, true)] {
            assert!(
                backend
                    .validate_grant(&Grant {
                        access,
                        clipboard_write: clipboard,
                        ..grant.clone()
                    })
                    .is_err()
            );
        }
        backend.validate_grant(&grant)?;
        backend.release()?;
        let capture = backend.capture(&picked)?;
        assert_eq!(capture.geometry.revision, 8);
        assert_eq!(capture.image.dimensions(), (1, 1));
        assert_eq!(
            backend
                .invoke_accessibility(&picked, 0, &cancelled)
                .unwrap_err()
                .error
                .code,
            ErrorCode::CapabilityUnavailable
        );
        let input = backend
            .perform(
                &picked,
                capture.geometry,
                &Input::Move {
                    point: Point { x: 0, y: 0 },
                },
                &cancelled,
            )
            .unwrap_err();
        assert_eq!(
            input.downcast::<BackendInputFailure>()?.delivery,
            Delivery::NotSent
        );
        let paste = backend
            .paste(&picked, capture.geometry, "fixture", &cancelled)
            .unwrap_err();
        assert_eq!(
            paste.downcast::<BackendInputFailure>()?.delivery,
            Delivery::NotSent
        );
        assert!(
            backend
                .validate_grant(&grant)
                .unwrap_err()
                .to_string()
                .contains("no longer shared")
        );
        backend.close()?;
        assert!(backend.helper.stdin.is_none());
        assert!(backend.helper.child.try_wait()?.unwrap().success());
        assert!(backend.capture(&picked).is_err());
        Ok(())
    }

    #[test]
    fn native_selection_cancellation_reaps_a_stalled_helper() -> Result<()> {
        let ready = env::temp_dir().join(format!("vanora-picker-{}", uuid::Uuid::new_v4()));
        let helper = Helper::spawn(Command::new("/bin/sh").args([
            "-eu",
            "-c",
            r#"
IFS= read -r request
test "$request" = '{"op":"probe"}'
printf '%s\n' '{"result":{"screen":false,"input":false,"sessionActive":true,"nativePicker":true}}'
IFS= read -r request
test "$request" = '{"op":"selectNative"}'
: > "$1"
if IFS= read -r extra; then exit 1; fi
# Deliberately report success only after the caller has cancelled and closed stdin.
printf '%s\n' '{"result":null}'
"#,
            "fixture",
            ready.to_str().context("fixture path must be UTF-8")?,
        ]))?;
        let mut backend = MacDesktop::from_helper(helper)?;
        let cancelled = AtomicBool::new(false);
        let (result, began) = thread::scope(|scope| {
            let canceller = scope.spawn(|| {
                let until = Instant::now() + Duration::from_secs(2);
                while !ready.exists() && Instant::now() < until {
                    thread::sleep(Duration::from_millis(5));
                }
                let began = ready.exists();
                cancelled.store(true, Ordering::Release);
                began
            });
            let result = backend.select_native_target(Access::Observe, &cancelled);
            (result, canceller.join().unwrap())
        });
        let _ = std::fs::remove_file(ready);
        assert!(began);
        assert_eq!(result.unwrap_err().code, ErrorCode::Cancelled);
        assert!(backend.native_target.is_none());
        assert!(backend.helper.stdin.is_none());
        assert!(backend.helper.child.try_wait()?.unwrap().success());
        Ok(())
    }

    #[test]
    fn native_close_reaps_the_helper_even_when_it_reports_an_error() -> Result<()> {
        let helper = Helper::spawn(Command::new("/bin/sh").args([
            "-eu", "-c", r#"
IFS= read -r request
test "$request" = '{"op":"probe"}'
printf '%s\n' '{"result":{"screen":false,"input":false,"sessionActive":true,"nativePicker":true}}'
IFS= read -r request
test "$request" = '{"op":"selectNative"}'
printf '%s\n' '{"result":null}'
IFS= read -r request
test "$request" = '{"op":"closeNative"}'
printf '%s\n' '{"error":{"code":"backend_unavailable","message":"stop failed","delivery":"not_sent"}}'
if IFS= read -r extra; then exit 1; fi
"#,
        ]))?;
        let mut backend = MacDesktop::from_helper(helper)?;
        backend.select_native_target(Access::Observe, &AtomicBool::new(false))?;
        backend.close()?;
        assert!(backend.native_target.is_none());
        assert!(backend.helper.stdin.is_none());
        assert!(backend.helper.child.try_wait()?.unwrap().success());
        Ok(())
    }

    #[test]
    fn older_helper_without_native_capability_keeps_the_screen_recording_gate() -> Result<()> {
        fn fixture(screen: &str) -> Result<MacDesktop> {
            MacDesktop::from_helper(Helper::spawn(Command::new("/bin/sh").args([
                "-eu",
                "-c",
                r#"
IFS= read -r request
test "$request" = '{"op":"probe"}'
printf '{"result":{"screen":%s,"input":1}}\n' "$1"
"#,
                "fixture",
                screen,
            ]))?)
        }
        let legacy = fixture("true")?;
        assert!(!legacy.supports_native_selection(Access::Observe));
        assert!(legacy.status()?.keyboard);
        assert!(
            fixture("false")
                .err()
                .unwrap()
                .to_string()
                .contains("Screen Recording")
        );
        Ok(())
    }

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
            accessibility_actions: false,
            clipboard_paste: false,
            clipboard_write: false,
            target_ids: TargetIds::default(),
            scoped_target: None,
            native_picker: false,
            native_target: None,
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
        let snapshot = desktop.accessibility_snapshot(&target, &cancelled)?;
        assert!(snapshot.invokable_nodes.is_empty());
        let tree = snapshot.tree;
        assert_eq!(tree.nodes[0].role, "AXWindow");
        assert_eq!(tree.nodes[0].label.as_deref(), Some("fixture"));
        Ok(())
    }

    #[test]
    fn interactive_snapshot_sends_only_the_native_target_and_index_for_input() -> Result<()> {
        let mut desktop = MacDesktop {
            helper: Helper::spawn(Command::new("/bin/sh").args([
                "-eu", "-c", r#"
IFS= read -r request
test "$request" = '{"op":"accessibility_snapshot","target":"window:39:10:0.000000"}'
printf '%s\n' '{"result":{"tree":{"nodes":[{"depth":0,"role":"AXButton"}],"truncated":false},"invokableNodes":[0]}}'
IFS= read -r request
case "$request" in
    '{"nodeIndex":0,"op":"invoke_accessibility","target":"window:39:10:0.000000"}'|'{"op":"invoke_accessibility","target":"window:39:10:0.000000","nodeIndex":0}') ;;
    *) exit 1 ;;
esac
printf '%s\n' '{"error":{"code":"delivery_unknown","message":"native confirmation lost","delivery":"unknown"}}'
IFS= read -r request
test "$request" = '{"op":"discard_accessibility"}'
printf '%s\n' '{"result":null}'
"#,
            ]))?,
            input_allowed: true,
            accessibility_actions: true,
            clipboard_paste: false,
            clipboard_write: false,
            target_ids: TargetIds::default(),
            scoped_target: None,
            native_picker: false,
            native_target: None,
        };
        let target = desktop
            .target_ids
            .refresh(vec![Target {
                id: "window:39:10:0.000000".into(),
                title: "fixture".into(),
                kind: TargetKind::Window,
            }])
            .remove(0);
        let cancelled = AtomicBool::new(false);
        let snapshot = desktop.accessibility_snapshot(&target, &cancelled)?;
        assert_eq!(snapshot.invokable_nodes, [0]);
        let error = desktop
            .invoke_accessibility(&target, 0, &AtomicBool::new(true))
            .unwrap_err();
        assert_eq!(error.error.code, ErrorCode::Cancelled);
        assert_eq!(error.delivery, Delivery::NotSent);
        let error = desktop
            .invoke_accessibility(&target, 0, &cancelled)
            .unwrap_err();
        assert_eq!(error.error.message, "native confirmation lost");
        assert_eq!(error.delivery, Delivery::Unknown);
        desktop.discard_accessibility_snapshot();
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
            accessibility_actions: false,
            clipboard_paste: false,
            clipboard_write: false,
            target_ids: TargetIds::default(),
            scoped_target: None,
            native_picker: false,
            native_target: None,
        };
        let mut grant = Grant {
            desktop_session_id: "test".into(),
            scope: Scope::TestDesktop,
            access: Access::Control,
            clipboard_write: false,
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

    #[test]
    fn scoped_window_probe_distinguishes_invisibility_from_closure() -> Result<()> {
        let mut desktop = MacDesktop {
            helper: Helper::spawn(Command::new("/bin/sh").args([
                "-eu",
                "-c",
                r#"
fixture='{"id":"window:39:10:0.000000","title":"fixture","kind":"window"}'
replacement='{"id":"window:39:11:0.000000","title":"fixture","kind":"window"}'
probe() {
    IFS= read -r request
    test "$request" = '{"op":"probe","windowTarget":"window:39:10:0.000000"}'
    printf '{"result":{"screen":true,"input":true%s}}\n' "$1"
}
targets() {
    IFS= read -r request
    test "$request" = '{"op":"targets"}'
    printf '{"result":[%s]}\n' "$1"
}
targets "$fixture"
probe ',"windowPresent":true'
targets "$replacement"
probe ',"windowPresent":true'
probe ''
targets "$fixture,$replacement"
probe ',"windowPresent":false'
"#,
            ]))?,
            input_allowed: true,
            accessibility_actions: false,
            clipboard_paste: false,
            clipboard_write: false,
            target_ids: TargetIds::default(),
            scoped_target: None,
            native_picker: false,
            native_target: None,
        };
        let target = desktop.targets()?.remove(0);
        let grant = Grant {
            desktop_session_id: "window-fixture".into(),
            scope: Scope::Target {
                target_id: target.id.clone(),
            },
            access: Access::Observe,
            clipboard_write: false,
            max_image_width: 100,
            max_image_height: 100,
        };

        desktop.validate_grant(&grant)?;
        assert!(desktop.targets()?.is_empty());
        desktop.validate_grant(&grant)?;
        desktop.validate_grant(&grant)?;
        assert_eq!(
            desktop.target_ids.resolve(&target)?.id,
            "window:39:10:0.000000"
        );
        let [restored] = desktop
            .targets()?
            .try_into()
            .expect("one authorized target");
        assert_eq!(restored.id, target.id);
        assert_eq!(
            desktop.validate_grant(&grant).unwrap_err().to_string(),
            "The selected macOS window closed"
        );
        Ok(())
    }

    #[test]
    fn idle_scoped_display_closes_only_after_confirmed_disconnection() -> Result<()> {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(1, 1).write_to(&mut png, ImageFormat::Png)?;
        let png = STANDARD.encode(png.into_inner());
        let mut backend = MacDesktop {
            helper: Helper::spawn(Command::new("/bin/sh").args([
                "-eu", "-c", r#"
selected='{"id":"display:39","title":"selected display","kind":"display"}'
other='{"id":"display:40","title":"other display","kind":"display"}'
probe() {
    IFS= read -r request
    case "$request" in
        '{"op":"probe","displayTarget":"display:39"}'|'{"displayTarget":"display:39","op":"probe"}') ;;
        *) exit 1 ;;
    esac
    printf '{"result":{"screen":true,"input":true%s}}\n' "$1"
}
targets() {
    IFS= read -r request
    test "$request" = '{"op":"targets"}'
    printf '{"result":[%s]}\n' "$1"
}
targets "$selected,$other"
# Older helpers did not return the connected-display result.
probe ''
targets "$selected,$other"
IFS= read -r request
test "$request" = '{"op":"capture","target":"display:39"}'
printf '{"result":{"png":"%s","x":0,"y":0,"width":1,"height":1,"revision":1}}\n' "$1"
probe ',"displayPresent":true'
targets "$other"
# A failed query also omits the result.
probe ''
probe ',"displayPresent":true'
targets "$other,$selected"
probe ',"displayPresent":false'
IFS= read -r request
test "$request" = '{"op":"release"}'
printf '%s\n' '{"result":null}'
"#,
                "fixture", &png,
            ]))?,
            input_allowed: true,
            accessibility_actions: false,
            clipboard_paste: false,
            clipboard_write: false,
            target_ids: TargetIds::default(),
            scoped_target: None,
            native_picker: false,
            native_target: None,
        };
        let selected = backend.targets()?.remove(0);
        let id = "display-lifetime";
        let (mut desktop, initial) = DesktopSession::open(
            Box::new(backend),
            Grant {
                desktop_session_id: id.into(),
                scope: Scope::Display {
                    target_id: selected.id.clone(),
                },
                access: Access::Control,
                clipboard_write: false,
                max_image_width: 100,
                max_image_height: 100,
            },
        )?;
        assert!(matches!(initial, Reply::Session { frame: Some(_), .. }));
        let cancelled = AtomicBool::new(false);
        let status = Request::Status {
            desktop_session_id: id.into(),
        };
        let targets = Request::Targets {
            desktop_session_id: id.into(),
        };
        assert!(
            matches!(desktop.execute(targets.clone(), &cancelled), Reply::Targets { targets } if targets.is_empty())
        );
        assert!(
            matches!(desktop.execute(status.clone(), &cancelled), Reply::Session { session, frame: None } if session.state == SessionState::Active)
        );
        assert!(
            matches!(desktop.execute(targets, &cancelled), Reply::Targets { targets } if targets == [selected])
        );
        assert!(
            matches!(desktop.execute(status, &cancelled), Reply::Session { session, frame: None } if session.state == SessionState::Closed && session.target.is_none())
        );
        assert!(
            matches!(desktop.execute(Request::Observe { desktop_session_id: id.into(), crop: None }, &cancelled),
            Reply::Error { error } if error.code == ErrorCode::SessionClosed)
        );
        Ok(())
    }

    #[test]
    fn paste_wire_requires_an_authorized_grant_and_distinguishes_clipboard_changes() -> Result<()> {
        let mut desktop = MacDesktop {
            helper: Helper::spawn(Command::new("/bin/sh").args([
                "-eu", "-c", r#"
for step in denied granted; do
    IFS= read -r request
    test "$request" = '{"op":"probe"}'
    printf '%s\n' '{"result":{"screen":true,"input":true,"clipboardPaste":true}}'
done
IFS= read -r request
for field in '"clipboardWrite":true' '"kind":"paste"' '"text":"Vanora 粘贴 👩‍🚀"' '"revision":3' '"target":"window:39:10:0.000000"'; do
    case "$request" in
        *"$field"*) ;;
        *) exit 1 ;;
    esac
done
printf '%s\n' '{"error":{"code":"clipboard_changed","message":"focus was lost after the write","delivery":"not_sent"}}'
IFS= read -r lost_reply
"#,
            ]))?,
            input_allowed: true,
            accessibility_actions: false,
            clipboard_paste: true,
            clipboard_write: false,
            target_ids: TargetIds::default(),
            scoped_target: None,
            native_picker: false,
            native_target: None,
        };
        let target = desktop
            .target_ids
            .refresh(vec![Target {
                id: "window:39:10:0.000000".into(),
                kind: TargetKind::Window,
                title: "fixture".into(),
            }])
            .remove(0);
        let geometry = Geometry {
            x: 0,
            y: 0,
            width: 40,
            height: 40,
            revision: 3,
        };
        let mut grant = Grant {
            desktop_session_id: "paste-fixture".into(),
            scope: Scope::TestDesktop,
            access: Access::Control,
            clipboard_write: false,
            max_image_width: 100,
            max_image_height: 100,
        };
        let text = "Vanora 粘贴 👩‍🚀";
        let cancelled = AtomicBool::new(false);
        desktop.validate_grant(&grant)?;
        let denied = desktop
            .paste(&target, geometry, text, &cancelled)
            .unwrap_err()
            .downcast::<BackendInputFailure>()?;
        assert_eq!(denied.error.code, ErrorCode::PermissionDenied);
        assert_eq!(denied.delivery, Delivery::NotSent);

        grant.clipboard_write = true;
        desktop.validate_grant(&grant)?;
        let changed = desktop
            .paste(&target, geometry, text, &cancelled)
            .unwrap_err()
            .downcast::<BackendInputFailure>()?;
        assert_eq!(changed.error.code, ErrorCode::ClipboardChanged);
        assert_eq!(changed.delivery, Delivery::NotSent);
        let unknown = desktop
            .paste(&target, geometry, text, &cancelled)
            .unwrap_err()
            .downcast::<BackendInputFailure>()?;
        assert_eq!(unknown.error.code, ErrorCode::ClipboardChanged);
        assert_eq!(unknown.delivery, Delivery::Unknown);
        Ok(())
    }

    struct Fixture(Child);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn launch_fixture(arguments: &[&str]) -> Result<(Fixture, String, mpsc::Receiver<String>)> {
        let program = env::var_os("VANORA_MACOS_DESKTOP_FIXTURE")
            .context("run src/macos/smoke.sh to build the native fixture")?;
        let title = format!("Vanora desktop smoke {}", uuid::Uuid::new_v4());
        let mut fixture = Fixture(
            Command::new(program)
                .arg(&title)
                .args(arguments)
                .stdin(Stdio::piped())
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
        await_fixture_event(&receive, "ready")?;
        Ok((fixture, title, receive))
    }

    fn await_fixture_event(events: &mpsc::Receiver<String>, expected: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let event = events
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .with_context(|| format!("fixture did not receive {expected}"))?;
            if event == expected {
                return Ok(());
            }
        }
    }

    fn fixture_target(backend: &mut dyn Backend, title: &str) -> Result<Target> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(target) = backend
                .targets()?
                .into_iter()
                .find(|target| target.title == title)
            {
                return Ok(target);
            }
            ensure!(
                Instant::now() < deadline,
                "fixture window was not visible to ScreenCaptureKit"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    #[ignore = "requires an interactive macOS desktop and authorization to replace its clipboard"]
    fn native_desktop_clipboard_paste() -> Result<()> {
        let (mut fixture, title, events) = launch_fixture(&[])?;
        let commands = fixture
            .0
            .stdin
            .as_mut()
            .context("fixture stdin unavailable")?;
        writeln!(commands, "focus-paste")?;
        commands.flush()?;
        await_fixture_event(&events, "paste-focused")?;
        let mut backend = connect()?;
        let target = fixture_target(&mut *backend, &title)?;
        let session_id = "macos-clipboard-fixture";
        let (mut desktop, initial) = DesktopSession::open(
            backend,
            Grant {
                desktop_session_id: session_id.into(),
                scope: Scope::TestDesktop,
                access: Access::Control,
                clipboard_write: true,
                max_image_width: 512,
                max_image_height: 512,
            },
        )?;
        assert!(
            matches!(initial, Reply::Session {session, ..} if session.capabilities.clipboard_write)
        );
        let token = AtomicBool::new(false);
        let Reply::Session {
            frame: Some(before),
            ..
        } = desktop.execute(
            Request::Select {
                desktop_session_id: session_id.into(),
                target_id: target.id,
            },
            &token,
        )
        else {
            anyhow::bail!("fixture window was not captured before paste");
        };
        let Reply::Act { result } = desktop.execute(
            Request::Act {
                desktop_session_id: session_id.into(),
                frame_id: before.frame_id.clone(),
                actions: vec![Action::Type {
                    text: "Vanora 粘贴 👩‍🚀".into(),
                    method: TypeMethod::Paste,
                }],
                observe_after: true,
            },
            &token,
        ) else {
            anyhow::bail!("the desktop did not return a paste result");
        };
        assert_eq!(
            result.outcome,
            ActionOutcome::Completed,
            "{:?}",
            result.error
        );
        assert_eq!(result.delivery, Delivery::Sent);
        await_fixture_event(&events, "paste-text")?;
        assert!(result.frame.is_some());
        let Reply::Observation { frame: after } = desktop.execute(
            Request::Observe {
                desktop_session_id: session_id.into(),
                crop: None,
            },
            &token,
        ) else {
            anyhow::bail!("fixture window was not captured after paste");
        };
        ensure!(
            after.data != before.data,
            "the native fixture did not repaint after paste"
        );
        desktop.close()?;
        Ok(())
    }

    #[test]
    #[ignore = "requires an interactive macOS desktop, an authorized helper, and the native smoke fixture"]
    fn native_desktop() -> Result<()> {
        let negative_origin =
            env::var_os("VANORA_MACOS_DESKTOP_NEGATIVE_ORIGIN").is_some_and(|value| value == "1");
        let argument = negative_origin.then_some("--negative-origin");
        let (mut fixture, title, mut receive) = launch_fixture(argument.as_slice())?;
        let layout = if negative_origin {
            Some(
                receive
                    .recv_timeout(Duration::from_secs(5))
                    .context("the fixture did not report its negative-origin display geometry")?,
            )
        } else {
            None
        };
        let await_event = |expected| await_fixture_event(&receive, expected);
        let mut backend = connect()?;
        ensure!(
            backend.capabilities().keyboard,
            "grant macOS Accessibility before running this test"
        );
        let target = fixture_target(&mut *backend, &title)?;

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
        let interactive = backend.accessibility_snapshot(&target, &cancelled)?;
        let press = interactive
            .invokable_nodes
            .iter()
            .copied()
            .find(|index| {
                interactive.tree.nodes[*index].label.as_deref() == Some("Vanora press fixture")
            })
            .context("the enabled fixture button did not expose an accessibility action")?;
        ensure!(
            interactive.invokable_nodes.iter().all(|index| {
                interactive.tree.nodes[*index].label.as_deref() != Some("Vanora disabled fixture")
            }),
            "the disabled button exposed an accessibility action"
        );
        backend.invoke_accessibility(&target, press, &cancelled)?;
        await_event("accessible-press")?;
        let stale = backend
            .invoke_accessibility(&target, press, &cancelled)
            .unwrap_err();
        assert_eq!(stale.error.code, ErrorCode::SnapshotStale);
        assert_eq!(stale.delivery, Delivery::NotSent);
        let initial = backend.capture(&target)?;
        if let Some(layout) = layout {
            verify_negative_origin(&layout, initial.geometry)?;
        }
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
        verify_held_key_cancellation(&mut *backend, &target, updated.geometry, &mut receive)?;
        verify_frame_coordinates(backend, target, &mut fixture, &receive, &cancelled)
    }

    fn verify_held_key_cancellation(
        backend: &mut dyn Backend,
        target: &Target,
        geometry: Geometry,
        events: &mut mpsc::Receiver<String>,
    ) -> Result<()> {
        let cancelled = AtomicBool::new(false);
        let result = thread::scope(|scope| {
            let cancel = &cancelled;
            let pressed_events = &mut *events;
            let cancel_after_press = scope.spawn(move || {
                let pressed = await_fixture_event(pressed_events, "hold-key-down");
                cancel.store(true, Ordering::Release);
                pressed
            });
            let result = backend.perform(
                target,
                geometry,
                &Input::Keypress {
                    key: "ArrowLeft".into(),
                    modifiers: Vec::new(),
                    hold_ms: 3_000,
                },
                &cancelled,
            );
            cancel_after_press.join().expect("watch fixture key down")?;
            Ok::<_, anyhow::Error>(result)
        })?;
        let failure = result
            .expect_err("held key must report cancellation")
            .downcast::<BackendInputFailure>()?;
        assert_eq!(failure.error.code, ErrorCode::Cancelled);
        assert_eq!(failure.delivery, Delivery::Unknown);
        await_fixture_event(events, "hold-key-up")?;

        backend.perform(
            target,
            geometry,
            &Input::Keypress {
                key: "ArrowDown".into(),
                modifiers: Vec::new(),
                hold_ms: 0,
            },
            &AtomicBool::new(false),
        )?;
        await_fixture_event(events, "arrow")
    }

    #[test]
    #[ignore = "requires an interactive macOS desktop for manual lock, unlock, and permission changes"]
    fn native_permission_revocation() -> Result<()> {
        let (_fixture, title, _events) = launch_fixture(&[])?;
        let open = |access, session_id: &str| -> Result<DesktopSession> {
            let mut backend = connect()?;
            let target = fixture_target(&mut *backend, &title)?;
            let scope = match access {
                Access::Control => Scope::TestDesktop,
                Access::Observe => Scope::Target {
                    target_id: target.id.clone(),
                },
            };
            let (mut desktop, reply) = DesktopSession::open(
                backend,
                Grant {
                    desktop_session_id: session_id.into(),
                    scope,
                    access,
                    clipboard_write: false,
                    max_image_width: 128,
                    max_image_height: 128,
                },
            )?;
            assert!(matches!(reply, Reply::Session { frame: Some(_), .. }));
            if access == Access::Control {
                assert!(matches!(
                    desktop.execute(
                        Request::Select {
                            desktop_session_id: session_id.into(),
                            target_id: target.id,
                        },
                        &AtomicBool::new(false),
                    ),
                    Reply::Session { frame: Some(_), .. }
                ));
            }
            Ok(desktop)
        };
        let observation = |desktop: &mut DesktopSession| {
            desktop.execute(
                Request::Observe {
                    desktop_session_id: desktop.desktop_session_id().into(),
                    crop: None,
                },
                &AtomicBool::new(false),
            )
        };

        let mut locked_control = open(Access::Control, "macos-lock-control")?;
        eprintln!(
            "Choose Lock Screen from the Apple menu. Leave this Mac locked for at least five seconds, then unlock it."
        );
        await_native_revocation(&mut locked_control, "The macOS desktop session ended")?;
        let locked = connect()
            .err()
            .context("a fresh helper could connect before unlock was detected")?;
        ensure!(
            locked.to_string() == REQUIRES_UNLOCKED_DESKTOP,
            "a fresh helper failed for an unexpected reason while locked: {locked}"
        );

        let deadline = Instant::now() + Duration::from_secs(90);
        let mut control = loop {
            match open(Access::Control, "macos-revocation-control") {
                Ok(desktop) => break desktop,
                Err(error) if error.to_string() == REQUIRES_UNLOCKED_DESKTOP => {
                    ensure!(
                        Instant::now() < deadline,
                        "the helper still could not connect after waiting for unlock"
                    );
                    thread::sleep(Duration::from_millis(500));
                }
                Err(error) => return Err(error),
            }
        };
        assert!(matches!(
            observation(&mut locked_control),
            Reply::Error { error } if error.code == ErrorCode::SessionClosed
        ));
        eprintln!("A fresh control grant works after unlock. The original grant remains closed.");

        let mut observe = open(Access::Observe, "macos-revocation-observe")?;
        eprintln!(
            "In System Settings → Privacy & Security → Accessibility, turn off Vanora. Leave Screen Recording enabled."
        );
        await_native_revocation(&mut control, "requires Accessibility")?;
        assert!(matches!(
            observation(&mut observe),
            Reply::Observation { .. }
        ));

        eprintln!(
            "The control grant closed and observation still works. Turn off Vanora under Screen Recording (Screen & System Audio Recording on newer macOS)."
        );
        await_native_revocation(&mut observe, "Screen Recording access was revoked")?;
        for desktop in [&mut control, &mut observe] {
            assert!(matches!(
                observation(desktop),
                Reply::Error { error } if error.code == ErrorCode::SessionClosed
            ));
        }
        Ok(())
    }

    fn await_native_revocation(desktop: &mut DesktopSession, reason: &str) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(90);
        loop {
            if let Err(error) = desktop.validate_grant() {
                ensure!(
                    error.code == ErrorCode::SessionClosed && error.message.contains(reason),
                    "the grant closed for an unexpected reason: {error}"
                );
                ensure!(desktop.is_closed(), "the grant remained active");
                return Ok(());
            }
            ensure!(
                Instant::now() < deadline,
                "the helper did not detect the desktop change within 90 seconds ({reason})"
            );
            thread::sleep(Duration::from_millis(250));
        }
    }

    fn verify_negative_origin(record: &str, capture: Geometry) -> Result<()> {
        let values = record
            .strip_prefix("negative-geometry ")
            .context("the fixture did not report its negative-origin display geometry")?
            .split_whitespace()
            .map(str::parse::<f64>)
            .collect::<std::result::Result<Vec<_>, _>>()?;
        let [display_x, display_y, x, y, width, height, scale] = values
            .try_into()
            .map_err(|_| anyhow!("incomplete negative-origin fixture geometry"))?;
        ensure!(
            [display_x, display_y, x, y, width, height, scale]
                .into_iter()
                .all(f64::is_finite)
                && (display_x < 0.0 || display_y < 0.0)
                && (capture.x < 0 || capture.y < 0)
                && width > 0.0
                && height > 0.0
                && scale >= 1.0,
            "fixture capture did not come from a negative Quartz origin with a valid backing scale"
        );
        assert_eq!(
            (f64::from(capture.x), f64::from(capture.y)),
            (x.floor(), y.floor())
        );
        assert_eq!(
            (f64::from(capture.width), f64::from(capture.height)),
            ((width * scale).floor(), (height * scale).floor()),
            "capture dimensions do not match the fixture's {scale}× backing scale"
        );
        eprintln!(
            "Native display origin ({display_x}, {display_y}), window origin ({x}, {y}), backing scale {scale}×, capture {}×{} pixels.",
            capture.width, capture.height
        );
        Ok(())
    }

    fn verify_frame_coordinates(
        backend: Box<dyn Backend>,
        target: Target,
        fixture: &mut Fixture,
        events: &mpsc::Receiver<String>,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let session_id = "macos-coordinate-fixture";
        let (mut desktop, _) = DesktopSession::open(
            backend,
            Grant {
                desktop_session_id: session_id.into(),
                scope: Scope::TestDesktop,
                access: Access::Control,
                clipboard_write: false,
                max_image_width: 128,
                max_image_height: 128,
            },
        )?;
        let Reply::Session {
            frame: Some(full), ..
        } = desktop.execute(
            Request::Select {
                desktop_session_id: session_id.into(),
                target_id: target.id,
            },
            cancelled,
        )
        else {
            anyhow::bail!("expected a scaled frame of the native fixture");
        };
        assert_eq!(full.width, 128);

        let act = |desktop: &mut DesktopSession, frame: &Frame, action| -> Result<ActResult> {
            let reply = desktop.execute(
                Request::Act {
                    desktop_session_id: session_id.into(),
                    frame_id: frame.frame_id.clone(),
                    actions: vec![action],
                    observe_after: true,
                },
                cancelled,
            );
            let Reply::Act { result } = reply else {
                anyhow::bail!("expected a macOS input result, got {reply:?}");
            };
            Ok(result)
        };
        let click = |desktop: &mut DesktopSession, frame: &Frame| -> Result<ActResult> {
            let point = blue_marker(frame)?;
            act(
                desktop,
                frame,
                Action::Click {
                    x: point.x,
                    y: point.y,
                    button: Button::Left,
                    count: 1,
                },
            )
        };
        let expect_click = |result: ActResult| -> Result<Frame> {
            assert_eq!(result.outcome, ActionOutcome::Completed, "{result:?}");
            assert_eq!(result.delivery, Delivery::Sent);
            assert_eq!(result.observation, Observation::Fresh);
            let event = events.recv_timeout(Duration::from_secs(5))?;
            let (x, y) = event
                .strip_prefix("point ")
                .and_then(|position| position.split_once(' '))
                .with_context(|| format!("expected a native pointer position, got {event:?}"))?;
            let (x, y) = (x.parse::<f64>()?, y.parse::<f64>()?);
            // A pixel in the scaled presentation spans two to three AppKit points.
            ensure!(
                (x - 260.0).abs() <= 3.0 && (y - 126.0).abs() <= 3.0,
                "the native click landed at ({x}, {y}) outside the center of the blue marker"
            );
            for expected in ["click", "release"] {
                assert_eq!(events.recv_timeout(Duration::from_secs(5))?, expected);
            }
            result
                .frame
                .context("click did not refresh the fixture frame")
        };

        let full = expect_click(click(&mut desktop, &full)?)?;
        let point = blue_marker(&full)?;
        ensure!(
            point.x >= 10
                && point.y >= 10
                && point.x + 10 <= full.width
                && point.y + 10 <= full.height,
            "the fixture marker is too close to a capture boundary"
        );
        let Reply::Observation { frame: crop } = desktop.execute(
            Request::Observe {
                desktop_session_id: session_id.into(),
                crop: Some(Crop {
                    frame_id: full.frame_id,
                    x: point.x - 10,
                    y: point.y - 10,
                    width: 20,
                    height: 20,
                }),
            },
            cancelled,
        ) else {
            anyhow::bail!("expected a zoomed crop around the fixture marker");
        };
        assert!(crop.width > 20 && crop.height > 20);
        let old = expect_click(click(&mut desktop, &crop)?)?;

        let commands = fixture
            .0
            .stdin
            .as_mut()
            .context("fixture stdin unavailable")?;
        let mut change_window = |command: &str, event: &str| -> Result<()> {
            writeln!(commands, "{command}")?;
            commands.flush()?;
            assert_eq!(events.recv_timeout(Duration::from_secs(5))?, event);
            Ok(())
        };
        let expect_rejection = |result: &ActResult, code| {
            assert_eq!(result.outcome, ActionOutcome::Failed, "{result:?}");
            assert_eq!(result.delivery, Delivery::NotSent);
            assert_eq!(result.error.as_ref().map(|error| error.code), Some(code));
            assert!(matches!(
                events.recv_timeout(Duration::from_millis(250)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
        };

        change_window("move", "moved")?;
        let stale = click(&mut desktop, &old)?;
        expect_rejection(&stale, ErrorCode::TargetChanged);
        assert_eq!(stale.observation, Observation::Fresh);
        let moved = stale
            .frame
            .context("move did not refresh the fixture frame")?;
        let visible = expect_click(click(&mut desktop, &moved)?)?;

        change_window("resize", "resized")?;
        let stale = click(&mut desktop, &visible)?;
        expect_rejection(&stale, ErrorCode::TargetChanged);
        assert_eq!(stale.observation, Observation::Fresh);
        let resized = stale
            .frame
            .context("resize did not refresh the fixture frame")?;
        ensure!(
            resized.height * visible.width > visible.height * resized.width,
            "the narrower fixture did not change the capture aspect ratio"
        );
        let visible = expect_click(click(&mut desktop, &resized)?)?;

        let shortcut = || Action::Keypress {
            key: "ArrowDown".into(),
            modifiers: vec![Modifier::Shift],
            hold_ms: 0,
        };
        change_window("focus-panel", "panel-focused")?;
        let blocked = act(&mut desktop, &visible, shortcut())?;
        expect_rejection(&blocked, ErrorCode::TargetUnsafe);
        let visible = blocked
            .frame
            .context("the unfocused window should remain visible")?;

        change_window("focus-main", "main-focused")?;
        let shortcut = act(&mut desktop, &visible, shortcut())?;
        assert_eq!(shortcut.outcome, ActionOutcome::Completed, "{shortcut:?}");
        assert_eq!(shortcut.delivery, Delivery::Sent);
        assert_eq!(events.recv_timeout(Duration::from_secs(5))?, "shift-arrow");
        let visible = shortcut
            .frame
            .context("the shortcut did not refresh the frame")?;

        let scoped_session_id = "macos-window-lifetime-fixture";
        let mut scoped_backend = connect()?;
        let scoped_target = fixture_target(&mut *scoped_backend, &target.title)?;
        let (mut scoped, initial) = DesktopSession::open(
            scoped_backend,
            Grant {
                desktop_session_id: scoped_session_id.into(),
                scope: Scope::Target {
                    target_id: scoped_target.id,
                },
                access: Access::Observe,
                clipboard_write: false,
                max_image_width: 128,
                max_image_height: 128,
            },
        )?;
        assert!(matches!(initial, Reply::Session { frame: Some(_), .. }));

        change_window("minimize", "miniaturized")?;
        let minimized = click(&mut desktop, &visible)?;
        expect_rejection(&minimized, ErrorCode::TargetChanged);
        assert_eq!(minimized.observation, Observation::Unavailable);
        assert!(minimized.frame.is_none());
        assert!(matches!(
            desktop.execute(
                Request::Observe {
                    desktop_session_id: session_id.into(),
                    crop: None,
                },
                cancelled,
            ),
            Reply::Error { error } if error.code == ErrorCode::CaptureUnavailable
        ));
        desktop.close()?;
        assert!(matches!(
            scoped.execute(Request::Targets { desktop_session_id: scoped_session_id.into() }, cancelled),
            Reply::Targets { targets } if targets.is_empty()
        ));
        change_window("restore", "restored")?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match scoped.execute(
                Request::Observe {
                    desktop_session_id: scoped_session_id.into(),
                    crop: None,
                },
                cancelled,
            ) {
                Reply::Observation { .. } => break,
                Reply::Error { error } if error.code == ErrorCode::CaptureUnavailable => (),
                reply => anyhow::bail!("the scoped grant did not survive minimization: {reply:?}"),
            }
            ensure!(
                Instant::now() < deadline,
                "the restored fixture could not be captured"
            );
            thread::sleep(Duration::from_millis(100));
        }

        change_window("close", "closed")?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if matches!(
                scoped.execute(Request::Status { desktop_session_id: scoped_session_id.into() }, cancelled),
                Reply::Session { session, frame: None } if session.state == SessionState::Closed
            ) {
                break;
            }
            ensure!(
                Instant::now() < deadline,
                "the idle grant remained open after the window closed"
            );
            thread::sleep(Duration::from_millis(100));
        }
        ensure!(
            fixture.0.try_wait()?.is_none(),
            "the fixture exited with its window"
        );
        Ok(())
    }

    fn blue_marker(frame: &Frame) -> Result<Point> {
        let capture = image::load_from_memory(&STANDARD.decode(&frame.data)?)?.into_rgba8();
        assert_eq!(capture.dimensions(), (frame.width, frame.height));
        let (points, sum_x, sum_y) = capture
            .enumerate_pixels()
            .filter(|(_, _, pixel)| {
                let [r, g, b, a] = pixel.0;
                a == 255 && b > r.saturating_add(90) && b > g.saturating_add(90)
            })
            .fold((0, 0, 0), |(points, sum_x, sum_y), (x, y, _)| {
                (points + 1, sum_x + x, sum_y + y)
            });
        ensure!(
            points >= 16,
            "captured fixture did not show its blue marker"
        );
        Ok(Point {
            x: (sum_x + points / 2) / points,
            y: (sum_y + points / 2) / points,
        })
    }
}
