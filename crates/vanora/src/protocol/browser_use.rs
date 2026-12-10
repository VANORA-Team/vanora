//! Typed operations on a browser owned by a local Vanora session.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// The model-facing tool name for the managed browser.
pub const TOOL_NAME: &str = "browser_use";

/// The previous tool name. It stays accepted so recorded transcripts and saved
/// tool rules written before the rename keep working.
pub(crate) const LEGACY_TOOL_NAME: &str = "browser";

/// Map a recorded tool name onto the canonical one. Only the aliases below are
/// recognized; every other name is returned unchanged.
pub(crate) fn canonical_tool_name(name: &str) -> &str {
    if is_tool_name(name) { TOOL_NAME } else { name }
}

/// Tool rule matching is case-insensitive, so alias detection is too.
pub(crate) fn is_tool_name(name: &str) -> bool {
    name.eq_ignore_ascii_case(TOOL_NAME) || name.eq_ignore_ascii_case(LEGACY_TOOL_NAME)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Engine {
    Chromium,
    Firefox,
}

impl Engine {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Chromium => "chromium",
            Self::Firefox => "firefox",
        }
    }
}

#[derive(Clone, Debug)]
pub struct LaunchOptions {
    pub engine: Engine,
    pub headless: bool,
    pub browser_path: Option<PathBuf>,
    pub driver_path: Option<PathBuf>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    Tabs,
    Open {
        url: String,
    },
    Navigate {
        tab_id: String,
        url: String,
    },
    Close {
        tab_id: String,
    },
    Snapshot {
        tab_id: String,
    },
    Screenshot {
        tab_id: String,
    },
    Click {
        tab_id: String,
        element_ref: String,
    },
    Fill {
        tab_id: String,
        element_ref: String,
        text: String,
    },
    Press {
        tab_id: String,
        key: String,
    },
    Scroll {
        tab_id: String,
        delta_x: i32,
        delta_y: i32,
    },
}

impl Request {
    pub const fn is_mutating(&self) -> bool {
        !matches!(
            self,
            Self::Tabs | Self::Snapshot { .. } | Self::Screenshot { .. }
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Tab {
    pub id: String,
    pub url: String,
    pub title: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Element {
    pub reference: String,
    pub role: String,
    pub name: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Snapshot {
    pub tab: Tab,
    pub document: String,
    pub text: String,
    pub elements: Vec<Element>,
}

/// The agent adapter handles pixels separately from the persistent tool result.
pub struct Screenshot {
    pub tab: Tab,
    pub width: u32,
    pub height: u32,
    pub png: Vec<u8>,
}

impl std::fmt::Debug for Screenshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Screenshot")
            .field("tab", &self.tab)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("byte_count", &self.png.len())
            .finish()
    }
}

#[derive(Debug)]
pub enum Reply {
    Tabs { tabs: Vec<Tab> },
    Tab { tab: Tab, delivery: Delivery },
    Snapshot { snapshot: Snapshot },
    Screenshot { screenshot: Screenshot },
    Done { delivery: Delivery },
}

/// Delivery records whether the browser acknowledged a command. It is
/// independent of whether the page produced the effect the caller intended.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    NotSent,
    Delivered,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    UnsupportedAction,
    TargetChanged,
    NotRunning,
    LaunchFailed,
    InvalidRequest,
    NavigationFailed,
    InputFailed,
    CaptureFailed,
    Disconnected,
    TimedOut,
    ProtocolError,
    Cancelled,
    PermissionDenied,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct Failure {
    pub code: ErrorCode,
    pub message: String,
    pub delivery: Delivery,
}

impl Failure {
    pub fn new(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            delivery: Delivery::NotSent,
        }
    }

    pub fn unknown(code: ErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            delivery: Delivery::Unknown,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Failure {}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_the_managed_browser_aliases_canonicalize() {
        assert_eq!(canonical_tool_name("browser_use"), "browser_use");
        assert_eq!(canonical_tool_name("browser"), "browser_use");
        assert_eq!(canonical_tool_name("Browser"), "browser_use");
        assert_eq!(canonical_tool_name("BROWSER_USE"), "browser_use");
        assert_eq!(canonical_tool_name("computer_use"), "computer_use");
        assert_eq!(canonical_tool_name("browser_start"), "browser_start");
        assert_eq!(canonical_tool_name("browse"), "browse");
    }

    #[test]
    fn requests_require_an_explicit_tab_for_input() {
        let value = json!({"action":"click","tab_id":"t1","element_ref":"doc1:e1"});
        let request: Request = serde_json::from_value(value.clone()).unwrap();
        assert!(request.is_mutating());
        assert_eq!(serde_json::to_value(request).unwrap(), value);

        assert!(
            serde_json::from_value::<Request>(json!({
                "action":"click","element_ref":"doc1:e1"
            }))
            .is_err()
        );
        assert!(
            serde_json::from_value::<Request>(json!({
                "action":"screenshot","tab_id":"t1","method":"Page.captureScreenshot"
            }))
            .is_err()
        );
    }

    #[test]
    fn ambiguous_delivery_is_distinct_from_pre_dispatch_failure() {
        let failure = Failure::unknown(ErrorCode::Disconnected, "Browser connection closed.");
        assert_eq!(
            serde_json::to_value(failure).unwrap(),
            json!({
                "code":"disconnected",
                "message":"Browser connection closed.",
                "delivery":"unknown"
            })
        );
        assert_eq!(
            Failure::new(ErrorCode::TargetChanged, "The document changed.").delivery,
            Delivery::NotSent
        );
    }
}
