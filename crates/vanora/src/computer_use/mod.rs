//! Native Computer Use backends for capture, accessibility, and input on authorized desktops.

mod helper;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod session;
#[cfg(any(target_os = "macos", windows))]
mod target_ids;
#[cfg(windows)]
mod windows;

use std::sync::atomic::AtomicBool;

use crate::protocol::computer_use::{Access, AccessibilityTree, Delivery, ErrorCode, Failure};
pub use crate::protocol::computer_use::{
    Button, Capabilities, Modifier, Point, Target, TargetKind,
};
use anyhow::Result;
pub use helper::{run_helper, run_registered_helper};
use image::RgbaImage;
pub use session::{BackendInputFailure, DesktopSession};
#[cfg(windows)]
pub use windows::listen_registered_windows_helper;

/// The identity and coordinate space of a particular capture.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Geometry {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub revision: u64,
}

pub struct Capture {
    pub image: RgbaImage,
    pub geometry: Geometry,
}

/// A scoped tree and the indices of nodes the backend can invoke.
pub struct AccessibilitySnapshot {
    pub tree: AccessibilityTree,
    pub invokable_nodes: Vec<usize>,
}

pub enum Input {
    Move {
        point: Point,
    },
    Click {
        point: Point,
        button: Button,
        count: u8,
    },
    Drag {
        path: Vec<Point>,
    },
    Scroll {
        point: Point,
        delta_x: i32,
        delta_y: i32,
    },
    Keypress {
        key: String,
        modifiers: Vec<Modifier>,
        hold_ms: u32,
    },
    Type {
        text: String,
    },
}

/// Backends own their connection to the graphical login session or test display.
/// Recheck target identity, geometry, and input routing before sending input.
pub trait Backend {
    /// Report whether an idle helper can show its native picker for this access.
    fn supports_native_selection(&self, _access: Access) -> bool {
        false
    }

    /// Ask the desktop user to choose a source and retain its native authorization.
    fn select_native_target(
        &mut self,
        _access: Access,
        _cancelled: &AtomicBool,
    ) -> Result<Target, Failure> {
        Err(Failure::new(
            ErrorCode::CapabilityUnavailable,
            "This desktop backend does not support native source selection.",
        ))
    }

    /// Activate any platform consent needed for an already authorized grant.
    fn authorize(
        &mut self,
        _grant: &crate::protocol::computer_use::Grant,
        _cancelled: &AtomicBool,
    ) -> Result<()> {
        Ok(())
    }

    /// Verify the platform authorization before using results cached under this grant.
    /// An error irrevocably closes the grant. A stale target should fail capture or input instead.
    fn validate_grant(&mut self, _grant: &crate::protocol::computer_use::Grant) -> Result<()> {
        Ok(())
    }

    fn targets(&mut self) -> Result<Vec<Target>>;
    fn capture(&mut self, target: &Target) -> Result<Capture>;

    /// Read the accessibility subtree of the already authorized target.
    fn accessibility(
        &mut self,
        _target: &Target,
        _cancelled: &AtomicBool,
    ) -> Result<AccessibilityTree, Failure> {
        Err(Failure::new(
            ErrorCode::CapabilityUnavailable,
            "This desktop backend does not provide accessibility observations.",
        ))
    }

    /// Read the tree and retain the native identities of any invokable nodes.
    fn accessibility_snapshot(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
    ) -> Result<AccessibilitySnapshot, Failure> {
        self.accessibility(target, cancelled)
            .map(|tree| AccessibilitySnapshot {
                tree,
                invokable_nodes: Vec::new(),
            })
    }

    /// Recheck the native identity and current input scope of the node before invoking it.
    /// The index refers only to the backend's latest interactive snapshot.
    fn invoke_accessibility(
        &mut self,
        _target: &Target,
        _node_index: usize,
        _cancelled: &AtomicBool,
    ) -> Result<(), BackendInputFailure> {
        Err(BackendInputFailure {
            error: Failure::new(
                ErrorCode::CapabilityUnavailable,
                "This desktop backend cannot invoke accessibility elements.",
            ),
            delivery: Delivery::NotSent,
        })
    }

    /// Release any native element identities retained for the latest interactive snapshot.
    fn discard_accessibility_snapshot(&mut self) {}

    fn perform(
        &mut self,
        target: &Target,
        geometry: Geometry,
        input: &Input,
        cancelled: &AtomicBool,
    ) -> Result<()>;
    fn capabilities(&self) -> Capabilities;

    fn clipboard_paste_supported(&self) -> bool {
        false
    }

    /// Write only the supplied text to the authorized desktop and send its paste shortcut.
    fn paste(
        &mut self,
        _target: &Target,
        _geometry: Geometry,
        _text: &str,
        _cancelled: &AtomicBool,
    ) -> Result<()> {
        Err(BackendInputFailure {
            error: Failure::new(
                ErrorCode::CapabilityUnavailable,
                "This desktop backend cannot paste from the clipboard.",
            ),
            delivery: Delivery::NotSent,
        }
        .into())
    }

    /// Check backend availability without opening a grant or requesting consent.
    fn status(&self) -> Result<Capabilities> {
        Ok(self.capabilities())
    }

    fn release(&mut self) -> Result<()> {
        Ok(())
    }

    /// End the backend session and release its input ownership.
    fn close(&mut self) -> Result<()> {
        self.release()
    }
}

/// Connect to the graphical session selected by the local operator.
pub fn connect(display: Option<&str>) -> Result<Box<dyn Backend>> {
    #[cfg(target_os = "linux")]
    {
        linux::connect(display)
    }
    #[cfg(target_os = "macos")]
    {
        let _ = display;
        macos::connect()
    }
    #[cfg(windows)]
    {
        let _ = display;
        windows::connect()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        let _ = display;
        anyhow::bail!("computer use is unavailable on this platform")
    }
}
