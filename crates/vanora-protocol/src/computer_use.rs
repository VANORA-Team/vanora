//! Computer use requests and the private desktop helper wire protocol.

use std::fmt;

use serde::{Deserialize, Serialize};

pub mod framing;
mod windows_endpoint;
pub use framing::MAX_RECORD_BYTES;
pub use windows_endpoint::{
    WINDOWS_DESKTOP_PIPE_CLIENT_ACCESS, valid_windows_desktop_sid, windows_desktop_pipe_path,
};

/// Latest version offered when negotiating a desktop helper connection.
pub const PROTOCOL_VERSION: u32 = NATIVE_SELECTION_AVAILABILITY_PROTOCOL_VERSION;
/// This version lets the runtime query whether the native chooser supports the requested access.
pub const NATIVE_SELECTION_AVAILABILITY_PROTOCOL_VERSION: u32 = 8;
/// This version can authorize a grant to write text to the desktop clipboard.
pub const CLIPBOARD_PROTOCOL_VERSION: u32 = 7;
/// This version lets the owner suspend input without releasing the desktop grant.
pub const DESKTOP_TAKEOVER_PROTOCOL_VERSION: u32 = 6;
/// This version lets a helper open a source through its native desktop chooser.
pub const NATIVE_SELECTION_PROTOCOL_VERSION: u32 = 5;
/// This version allows input through an element from a live accessibility snapshot.
pub const ACCESSIBILITY_ACTION_PROTOCOL_VERSION: u32 = 4;
/// This version adds read-only accessibility observations.
pub const ACCESSIBILITY_PROTOCOL_VERSION: u32 = 3;
/// This version adds independent input operation IDs.
pub const OPERATION_ID_PROTOCOL_VERSION: u32 = 2;
/// The initial version uses frame invalidation alone to prevent repeat input.
pub const LEGACY_PROTOCOL_VERSION: u32 = 1;
pub const SUPPORTED_PROTOCOL_VERSIONS: [u32; 8] = [
    PROTOCOL_VERSION,
    CLIPBOARD_PROTOCOL_VERSION,
    DESKTOP_TAKEOVER_PROTOCOL_VERSION,
    NATIVE_SELECTION_PROTOCOL_VERSION,
    ACCESSIBILITY_ACTION_PROTOCOL_VERSION,
    ACCESSIBILITY_PROTOCOL_VERSION,
    OPERATION_ID_PROTOCOL_VERSION,
    LEGACY_PROTOCOL_VERSION,
];
pub const MAX_ACTIONS: usize = 8;
pub const MAX_TEXT_BYTES: usize = 4 * 1024;
pub const MAX_BATCH_MS: u32 = 10_000;
pub const MAX_DRAG_POINTS: usize = 64;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Access {
    Observe,
    Control,
}

/// A source the model can request. The host resolves it into an authorized scope.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Source {
    UserSelected {},
    TestDesktop { environment_id: String },
}

/// Tool calls received from the model. Authorization is carried separately.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "action",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Request {
    Open {
        source: Source,
        access: Access,
        purpose: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        clipboard_write: bool,
    },
    Status {
        desktop_session_id: String,
    },
    Targets {
        desktop_session_id: String,
    },
    Select {
        desktop_session_id: String,
        target_id: String,
    },
    Observe {
        desktop_session_id: String,
        crop: Option<Crop>,
    },
    Accessibility {
        desktop_session_id: String,
    },
    Act {
        desktop_session_id: String,
        frame_id: String,
        actions: Vec<Action>,
        #[serde(default = "observe_after_default")]
        observe_after: bool,
    },
    Invoke {
        desktop_session_id: String,
        snapshot_id: String,
        element_id: String,
        #[serde(default = "observe_after_default")]
        observe_after: bool,
    },
    Close {
        desktop_session_id: String,
    },
}

fn observe_after_default() -> bool {
    true
}

impl Request {
    pub fn desktop_session_id(&self) -> Option<&str> {
        match self {
            Self::Open { .. } => None,
            Self::Status { desktop_session_id }
            | Self::Targets { desktop_session_id }
            | Self::Select {
                desktop_session_id, ..
            }
            | Self::Observe {
                desktop_session_id, ..
            }
            | Self::Accessibility { desktop_session_id }
            | Self::Act {
                desktop_session_id, ..
            }
            | Self::Invoke {
                desktop_session_id, ..
            }
            | Self::Close { desktop_session_id } => Some(desktop_session_id),
        }
    }

    /// Oldest helper protocol that can receive this request.
    pub fn minimum_protocol_version(&self) -> u32 {
        if self.uses_clipboard() {
            return CLIPBOARD_PROTOCOL_VERSION;
        }
        match self {
            Self::Accessibility { .. } => ACCESSIBILITY_PROTOCOL_VERSION,
            Self::Invoke { .. } => ACCESSIBILITY_ACTION_PROTOCOL_VERSION,
            _ => LEGACY_PROTOCOL_VERSION,
        }
    }

    pub fn uses_clipboard(&self) -> bool {
        match self {
            Self::Open {
                clipboard_write, ..
            } => *clipboard_write,
            Self::Act { actions, .. } => actions.iter().any(Action::uses_clipboard),
            _ => false,
        }
    }

    /// Whether dispatching the request can deliver input to the desktop.
    pub const fn sends_input(&self) -> bool {
        matches!(self, Self::Act { .. } | Self::Invoke { .. })
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open {
                source,
                access,
                purpose,
                clipboard_write,
            } => formatter
                .debug_struct("Open")
                .field("source", source)
                .field("access", access)
                .field("purpose", purpose)
                .field("clipboard_write", clipboard_write)
                .finish(),
            Self::Status { desktop_session_id } => formatter
                .debug_struct("Status")
                .field("desktop_session_id", desktop_session_id)
                .finish(),
            Self::Targets { desktop_session_id } => formatter
                .debug_struct("Targets")
                .field("desktop_session_id", desktop_session_id)
                .finish(),
            Self::Select {
                desktop_session_id,
                target_id,
            } => formatter
                .debug_struct("Select")
                .field("desktop_session_id", desktop_session_id)
                .field("target_id", target_id)
                .finish(),
            Self::Observe {
                desktop_session_id,
                crop,
            } => formatter
                .debug_struct("Observe")
                .field("desktop_session_id", desktop_session_id)
                .field("crop", crop)
                .finish(),
            Self::Accessibility { desktop_session_id } => formatter
                .debug_struct("Accessibility")
                .field("desktop_session_id", desktop_session_id)
                .finish(),
            Self::Act {
                desktop_session_id,
                frame_id,
                actions,
                observe_after,
            } => formatter
                .debug_struct("Act")
                .field("desktop_session_id", desktop_session_id)
                .field("frame_id", frame_id)
                .field("action_count", &actions.len())
                .field("observe_after", observe_after)
                .finish(),
            Self::Invoke {
                desktop_session_id,
                observe_after,
                ..
            } => formatter
                .debug_struct("Invoke")
                .field("desktop_session_id", desktop_session_id)
                .field("observe_after", observe_after)
                .finish_non_exhaustive(),
            Self::Close { desktop_session_id } => formatter
                .debug_struct("Close")
                .field("desktop_session_id", desktop_session_id)
                .finish(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Crop {
    pub frame_id: String,
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Point {
    pub x: u32,
    pub y: u32,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    #[default]
    Left,
    Right,
    Middle,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum Modifier {
    Ctrl,
    Shift,
    Alt,
    Meta,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TypeMethod {
    #[default]
    Keyboard,
    Paste,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Action {
    Move {
        x: u32,
        y: u32,
    },
    Click {
        x: u32,
        y: u32,
        #[serde(default)]
        button: Button,
        #[serde(default = "click_count_default")]
        count: u8,
    },
    Drag {
        path: Vec<Point>,
    },
    Scroll {
        x: u32,
        y: u32,
        delta_x: i32,
        delta_y: i32,
    },
    Keypress {
        key: String,
        #[serde(default)]
        modifiers: Vec<Modifier>,
        #[serde(default)]
        hold_ms: u32,
    },
    Type {
        text: String,
        #[serde(default)]
        method: TypeMethod,
    },
    Wait {
        duration_ms: u32,
    },
}

impl Action {
    fn uses_clipboard(&self) -> bool {
        matches!(
            self,
            Self::Type {
                method: TypeMethod::Paste,
                ..
            }
        )
    }
}

fn click_count_default() -> u8 {
    1
}

/// The sources the host has approved, as seen by a single desktop helper.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Scope {
    Target { target_id: String },
    Display { target_id: String },
    TestDesktop,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Grant {
    pub desktop_session_id: String,
    pub scope: Scope,
    pub access: Access,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clipboard_write: bool,
    pub max_image_width: u32,
    pub max_image_height: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Window,
    Display,
    /// A shared capture whose platform does not expose a native window or display identity.
    Surface,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Target {
    pub id: String,
    pub title: String,
    pub kind: TargetKind,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Capabilities {
    pub pointer: bool,
    pub keyboard: bool,
    pub text: bool,
    pub window_control: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub clipboard_write: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionState {
    Authorizing,
    Active,
    Paused,
    Closed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SessionInfo {
    pub desktop_session_id: String,
    pub state: SessionState,
    pub access: Access,
    pub scope: Scope,
    pub target: Option<Target>,
    pub capabilities: Capabilities,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Frame {
    pub frame_id: String,
    pub width: u32,
    pub height: u32,
    pub mime_type: String,
    /// Base64 image body for the model or an authorized live viewer.
    pub data: String,
}

/// Read-only accessibility data for the current desktop target.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccessibilityTree {
    pub nodes: Vec<AccessibilityNode>,
    pub truncated: bool,
}

impl fmt::Debug for AccessibilityTree {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("AccessibilityTree")
            .field("node_count", &self.nodes.len())
            .field("truncated", &self.truncated)
            .finish()
    }
}

/// A node in traversal order with bounded, optional application-provided text.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AccessibilityNode {
    pub depth: u32,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// An opaque element reference that may be invoked with its current snapshot.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct InvokableElement {
    /// Zero-based index into the snapshot's nodes in traversal order.
    pub node_index: usize,
    pub element_id: String,
}

impl fmt::Debug for InvokableElement {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("InvokableElement")
            .field("node_index", &self.node_index)
            .finish_non_exhaustive()
    }
}

/// Live image delivered only to a frontend authorized to view this desktop.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Preview {
    pub desktop_session_id: String,
    pub target_id: Option<String>,
    pub frame: Frame,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcome {
    Completed,
    Partial,
    Failed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Sent,
    NotSent,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Observation {
    Fresh,
    Unavailable,
    Skipped,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    InvalidRequest,
    BackendUnavailable,
    CapabilityUnavailable,
    PermissionDenied,
    DesktopBusy,
    SessionClosed,
    UserPaused,
    FrameStale,
    SnapshotStale,
    TargetChanged,
    TargetUnsafe,
    CaptureUnavailable,
    DeliveryUnknown,
    ClipboardChanged,
    Cancelled,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    pub code: ErrorCode,
    pub message: String,
}

impl Failure {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ActResult {
    pub outcome: ActionOutcome,
    pub completed_actions: usize,
    pub delivery: Delivery,
    pub observation: Observation,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame: Option<Frame>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failed_action_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<Failure>,
}

#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Reply {
    Session {
        session: SessionInfo,
        #[serde(skip_serializing_if = "Option::is_none")]
        frame: Option<Frame>,
    },
    Targets {
        targets: Vec<Target>,
    },
    Observation {
        frame: Frame,
    },
    Accessibility {
        #[serde(rename = "snapshotId")]
        snapshot_id: String,
        tree: AccessibilityTree,
    },
    AccessibilityInteractive {
        #[serde(rename = "snapshotId")]
        snapshot_id: String,
        tree: AccessibilityTree,
        invokable: Vec<InvokableElement>,
    },
    Act {
        result: ActResult,
    },
    Error {
        error: Failure,
    },
}

impl fmt::Debug for Reply {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Session { session, frame } => formatter
                .debug_struct("Session")
                .field("session", session)
                .field("frame", frame)
                .finish(),
            Self::Targets { targets } => formatter
                .debug_struct("Targets")
                .field("targets", targets)
                .finish(),
            Self::Observation { frame } => formatter
                .debug_struct("Observation")
                .field("frame", frame)
                .finish(),
            Self::Accessibility { tree, .. } => formatter
                .debug_struct("Accessibility")
                .field("tree", tree)
                .finish_non_exhaustive(),
            Self::AccessibilityInteractive {
                tree, invokable, ..
            } => formatter
                .debug_struct("AccessibilityInteractive")
                .field("tree", tree)
                .field("invokable_count", &invokable.len())
                .finish_non_exhaustive(),
            Self::Act { result } => formatter
                .debug_struct("Act")
                .field("result", result)
                .finish(),
            Self::Error { error } => formatter
                .debug_struct("Error")
                .field("error", error)
                .finish(),
        }
    }
}

/// A request ID belongs to one live helper connection.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HelperRequest {
    pub id: u64,
    pub command: HelperCommand,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum HelperCommand {
    Hello {
        version: u32,
    },
    /// Enumerate candidates for trusted local approval, before showing any tool reply.
    AvailableTargets,
    /// Check native chooser availability before asking for a source.
    NativeSelectionAvailability {
        access: Access,
    },
    Open {
        grant: Grant,
    },
    /// Ask the desktop user to consent to one source in the platform chooser.
    OpenNative {
        desktop_session_id: String,
        access: Access,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        clipboard_write: bool,
        max_image_width: u32,
        max_image_height: u32,
    },
    Execute {
        request: Request,
        /// A per-grant input batch ID, independent of the stdio request ID.
        #[serde(skip_serializing_if = "Option::is_none")]
        operation_id: Option<u64>,
    },
    Cancel {
        desktop_session_id: String,
    },
    /// Interrupt input and retain the native desktop grant while the owner takes over.
    Pause {
        desktop_session_id: String,
    },
    /// Resume a manually paused grant and replace its prior observation.
    Resume {
        desktop_session_id: String,
    },
}

impl HelperCommand {
    pub fn minimum_protocol_version(&self) -> u32 {
        match self {
            Self::NativeSelectionAvailability { .. } => {
                NATIVE_SELECTION_AVAILABILITY_PROTOCOL_VERSION
            }
            Self::Pause { .. } | Self::Resume { .. } => DESKTOP_TAKEOVER_PROTOCOL_VERSION,
            Self::Open { grant } if grant.clipboard_write => CLIPBOARD_PROTOCOL_VERSION,
            Self::OpenNative {
                clipboard_write: true,
                ..
            } => CLIPBOARD_PROTOCOL_VERSION,
            Self::OpenNative { .. } => NATIVE_SELECTION_PROTOCOL_VERSION,
            Self::Execute { request, .. } => request.minimum_protocol_version(),
            _ => LEGACY_PROTOCOL_VERSION,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HelperResponse {
    pub id: u64,
    pub reply: HelperReply,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum HelperReply {
    Hello { version: u32 },
    Targets { targets: Vec<Target> },
    NativeSelectionAvailability { available: bool },
    Result { result: Reply },
    Error { error: Failure },
}

#[cfg(test)]
mod tests {
    use serde_json::{from_value, json, to_value};

    use super::*;

    #[test]
    fn takeover_is_a_v6_helper_command_and_cannot_be_requested_by_the_model() {
        for command in ["pause", "resume"] {
            let wire = json!({"type": command, "desktopSessionId": "fixture"});
            let decoded: HelperCommand = from_value(wire.clone()).unwrap();
            assert_eq!(
                decoded.minimum_protocol_version(),
                DESKTOP_TAKEOVER_PROTOCOL_VERSION
            );
            assert_eq!(to_value(decoded).unwrap(), wire);
            assert!(
                from_value::<Request>(json!({"action": command, "desktopSessionId": "fixture"}))
                    .is_err()
            );
        }
    }

    #[test]
    fn native_open_does_not_accept_a_caller_selected_target() {
        let wire = json!({
            "type": "open_native", "desktopSessionId": "fixture", "access": "observe",
            "maxImageWidth": 100, "maxImageHeight": 120
        });
        let command: HelperCommand = from_value(wire.clone()).unwrap();
        assert_eq!(
            command.minimum_protocol_version(),
            NATIVE_SELECTION_PROTOCOL_VERSION
        );
        assert_eq!(to_value(command).unwrap(), wire);

        let mut opted_in = wire.clone();
        opted_in["access"] = json!("control");
        opted_in["clipboardWrite"] = json!(true);
        let command: HelperCommand = from_value(opted_in.clone()).unwrap();
        assert_eq!(
            command.minimum_protocol_version(),
            CLIPBOARD_PROTOCOL_VERSION
        );
        assert_eq!(to_value(command).unwrap(), opted_in);

        let mut supplied_target = wire;
        supplied_target["targetId"] = json!("arbitrary");
        assert!(from_value::<HelperCommand>(supplied_target).is_err());
    }

    #[test]
    fn native_selection_availability_is_a_strict_v8_helper_exchange() {
        assert_eq!(PROTOCOL_VERSION, 8);
        assert_eq!(SUPPORTED_PROTOCOL_VERSIONS, [8, 7, 6, 5, 4, 3, 2, 1]);

        for (access, label) in [(Access::Observe, "observe"), (Access::Control, "control")] {
            let wire = json!({"id": 42, "command": {
                "type": "native_selection_availability", "access": label
            }});
            let request: HelperRequest = from_value(wire.clone()).unwrap();
            assert_eq!(
                request.command,
                HelperCommand::NativeSelectionAvailability { access }
            );
            assert_eq!(
                request.command.minimum_protocol_version(),
                NATIVE_SELECTION_AVAILABILITY_PROTOCOL_VERSION
            );
            assert_eq!(to_value(request).unwrap(), wire);
        }
        for available in [true, false] {
            let wire = json!({"id": 42, "reply": {
                "type": "native_selection_availability", "available": available
            }});
            let response: HelperResponse = from_value(wire.clone()).unwrap();
            assert_eq!(
                response.reply,
                HelperReply::NativeSelectionAvailability { available }
            );
            assert_eq!(to_value(response).unwrap(), wire);
        }

        assert!(
            from_value::<HelperCommand>(json!({
                "type": "native_selection_availability", "access": "observe", "targetId": "display"
            }))
            .is_err()
        );
        assert!(
            from_value::<HelperReply>(json!({
                "type": "native_selection_availability", "available": true, "targetId": "display"
            }))
            .is_err()
        );
        assert!(
            from_value::<HelperCommand>(json!({"type": "native_selection_availability"})).is_err()
        );
        assert!(
            from_value::<HelperReply>(json!({"type": "native_selection_availability"})).is_err()
        );
        assert!(
            from_value::<Request>(json!({
                "action": "native_selection_availability", "access": "observe"
            }))
            .is_err()
        );
    }

    #[test]
    fn clipboard_is_opt_in_and_requires_v7_only_when_used() {
        let legacy = json!({
            "type": "open",
            "grant": {
                "desktopSessionId": "fixture", "scope": {"kind": "test_desktop"},
                "access": "control", "maxImageWidth": 100, "maxImageHeight": 120
            }
        });
        let command: HelperCommand = from_value(legacy.clone()).unwrap();
        assert_eq!(command.minimum_protocol_version(), LEGACY_PROTOCOL_VERSION);
        assert_eq!(to_value(command).unwrap(), legacy);

        let mut opted_in = legacy;
        opted_in["grant"]["clipboardWrite"] = json!(true);
        let command: HelperCommand = from_value(opted_in.clone()).unwrap();
        assert_eq!(
            command.minimum_protocol_version(),
            CLIPBOARD_PROTOCOL_VERSION
        );
        assert_eq!(to_value(command).unwrap(), opted_in);

        let paste: Request = from_value(json!({
            "action": "act", "desktopSessionId": "fixture", "frameId": "image",
            "actions": [{"type": "type", "method": "paste", "text": "clipboard fixture"}]
        }))
        .unwrap();
        assert_eq!(paste.minimum_protocol_version(), CLIPBOARD_PROTOCOL_VERSION);
        assert!(!format!("{paste:?}").contains("clipboard fixture"));

        let caps = to_value(Capabilities::default()).unwrap();
        assert!(caps.get("clipboardWrite").is_none());
        assert!(!from_value::<Capabilities>(caps).unwrap().clipboard_write);
    }

    #[test]
    fn accessibility_uses_a_distinct_and_strict_wire_shape() {
        let request = json!({"action":"accessibility","desktopSessionId":"fixture"});
        let decoded: Request = from_value(request.clone()).unwrap();
        assert_eq!(decoded.desktop_session_id(), Some("fixture"));
        assert_eq!(
            decoded.minimum_protocol_version(),
            ACCESSIBILITY_PROTOCOL_VERSION
        );
        assert!(!decoded.sends_input());
        assert_eq!(to_value(&decoded).unwrap(), request);
        assert!(
            from_value::<Request>(json!({
                "action":"accessibility","desktopSessionId":"fixture","targetId":"outside-scope"
            }))
            .is_err()
        );

        let reply = json!({
            "type":"accessibility",
            "snapshotId":"fixture-snapshot",
            "tree":{
                "nodes":[{"depth":0,"role":"AXWindow","text":"private desktop text"}],
                "truncated":false,
            },
        });
        let decoded: Reply = from_value(reply.clone()).unwrap();
        assert!(!format!("{decoded:?}").contains("private desktop text"));
        assert_eq!(to_value(decoded).unwrap(), reply);
        let mut injected = reply.clone();
        injected["tree"]["nodes"][0]["action"] = json!("press");
        assert!(from_value::<Reply>(injected).is_err());
        let mut injected = reply;
        injected["invokable"] = json!([]);
        assert!(from_value::<Reply>(injected).is_err());
    }

    #[test]
    fn invocation_requires_snapshot_and_element_references() {
        let request = json!({
            "action": "invoke",
            "desktopSessionId": "fixture",
            "snapshotId": "private-snapshot-token",
            "elementId": "private-element-token"
        });
        let decoded: Request = from_value(request.clone()).unwrap();
        assert_eq!(decoded.desktop_session_id(), Some("fixture"));
        assert_eq!(
            decoded.minimum_protocol_version(),
            ACCESSIBILITY_ACTION_PROTOCOL_VERSION
        );
        assert!(decoded.sends_input());
        assert_eq!(to_value(&decoded).unwrap()["observeAfter"], true);
        let debug = format!("{decoded:?}");
        assert!(!debug.contains("private-snapshot-token"));
        assert!(!debug.contains("private-element-token"));

        for field in ["snapshotId", "elementId"] {
            let mut malformed = request.clone();
            malformed.as_object_mut().unwrap().remove(field);
            assert!(from_value::<Request>(malformed).is_err());
        }
        for field in ["nodeIndex", "targetId", "nativeId", "operationId"] {
            let mut malformed = request.clone();
            malformed[field] = json!("host-owned");
            assert!(from_value::<Request>(malformed).is_err());
        }
        assert_eq!(
            to_value(ErrorCode::SnapshotStale).unwrap(),
            "snapshot_stale"
        );
    }

    #[test]
    fn interactive_snapshot_has_strict_fields_and_redacts_live_data_in_debug() {
        let reply = json!({
            "type": "accessibility_interactive",
            "snapshotId": "private-snapshot-token",
            "tree": {
                "nodes": [{"depth": 0, "role": "AXButton", "label": "private fixture label"}],
                "truncated": false
            },
            "invokable": [{"nodeIndex": 0, "elementId": "private-element-token"}]
        });
        let decoded: Reply = from_value(reply.clone()).unwrap();
        assert_eq!(to_value(&decoded).unwrap(), reply);
        let debug = format!("{decoded:?}");
        assert!(!debug.contains("private-snapshot-token"));
        assert!(!debug.contains("private-element-token"));
        assert!(!debug.contains("private fixture label"));

        let Reply::AccessibilityInteractive { invokable, .. } = decoded else {
            panic!("expected a v4 interactive accessibility snapshot");
        };
        assert!(!format!("{invokable:?}").contains("private-element-token"));
        let mut injected = reply;
        injected["invokable"][0]["nativeId"] = json!("native handle");
        assert!(from_value::<Reply>(injected).is_err());
    }

    #[test]
    fn tool_requests_use_documented_names_and_input_defaults() {
        let value = json!({
            "action": "act",
            "desktopSessionId": "desktop",
            "frameId": "frame",
            "actions": [
                {"type": "click", "x": 5, "y": 10},
                {"type": "type", "text": "视觉验收"},
                {"type": "wait", "durationMs": 100}
            ]
        });
        let request: Request = from_value(value).unwrap();
        assert_eq!(request.desktop_session_id(), Some("desktop"));
        assert_eq!(request.minimum_protocol_version(), LEGACY_PROTOCOL_VERSION);
        assert!(request.sends_input());
        assert_eq!(
            to_value(&request).unwrap(),
            json!({
                "action": "act",
                "desktopSessionId": "desktop",
                "frameId": "frame",
                "observeAfter": true,
                "actions": [
                    {"type": "click", "x": 5, "y": 10, "button": "left", "count": 1},
                    {"type": "type", "text": "视觉验收", "method": "keyboard"},
                    {"type": "wait", "durationMs": 100}
                ]
            })
        );
    }

    #[test]
    fn model_cannot_supply_host_grants_or_native_coordinates() {
        assert!(
            from_value::<Request>(json!({
                "action": "open",
                "source": {"kind": "user_selected", "targetId": "raw"},
                "access": "control",
                "purpose": "test"
            }))
            .is_err()
        );
        assert!(from_value::<Action>(json!({"type": "move", "x": -1, "y": 20})).is_err());
        assert!(
            from_value::<Action>(json!({"type": "click", "x": 2, "y": 3, "display": 0})).is_err()
        );
        assert!(
            from_value::<Request>(json!({
                "action": "act",
                "desktopSessionId": "desktop",
                "frameId": "frame",
                "actions": [{"type": "move", "x": 2, "y": 3}],
                "operationId": 1
            }))
            .is_err()
        );
    }

    #[test]
    fn helper_cancellation_preserves_correlation_and_session() {
        let value = json!({
            "id": 42,
            "command": {"type": "cancel", "desktopSessionId": "desktop"}
        });
        let request: HelperRequest = from_value(value.clone()).unwrap();
        assert_eq!(request.id, 42);
        assert_eq!(to_value(request).unwrap(), value);
    }
}
