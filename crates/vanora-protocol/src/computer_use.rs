//! Computer use requests and the private desktop helper wire protocol.

use std::fmt;

use serde::{Deserialize, Serialize};

pub mod framing;
pub use framing::MAX_RECORD_BYTES;

/// Version negotiated on the desktop helper connection before any requests.
pub const PROTOCOL_VERSION: u32 = 3;
/// This version adds independent input operation IDs.
pub const OPERATION_ID_PROTOCOL_VERSION: u32 = 2;
/// The initial version uses frame invalidation alone to prevent repeat input.
pub const LEGACY_PROTOCOL_VERSION: u32 = 1;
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
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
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
            | Self::Close { desktop_session_id } => Some(desktop_session_id),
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
    pub max_image_width: u32,
    pub max_image_height: u32,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TargetKind {
    Window,
    Display,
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
    FrameStale,
    TargetChanged,
    TargetUnsafe,
    CaptureUnavailable,
    DeliveryUnknown,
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

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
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
    Act {
        result: ActResult,
    },
    Error {
        error: Failure,
    },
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
    Open {
        grant: Grant,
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
    Result { result: Reply },
    Error { error: Failure },
}

#[cfg(test)]
mod tests {
    use serde_json::{from_value, json, to_value};

    use super::*;

    #[test]
    fn accessibility_uses_a_distinct_and_strict_wire_shape() {
        let request = json!({"action":"accessibility","desktopSessionId":"fixture"});
        let decoded: Request = from_value(request.clone()).unwrap();
        assert_eq!(decoded.desktop_session_id(), Some("fixture"));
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
        let mut injected = reply;
        injected["tree"]["nodes"][0]["action"] = json!("press");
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
