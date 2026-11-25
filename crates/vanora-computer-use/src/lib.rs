//! Capturing and controlling an authorized graphical desktop.

mod helper;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
mod session;
#[cfg(any(target_os = "macos", windows, test))]
mod target_ids;
#[cfg(windows)]
mod windows;

use std::sync::atomic::AtomicBool;

use anyhow::Result;
pub use helper::run_helper;
use image::RgbaImage;
pub use session::{BackendInputFailure, DesktopSession};
use vanora_protocol::computer_use::{AccessibilityTree, ErrorCode, Failure};
pub use vanora_protocol::computer_use::{
    Button, Capabilities, Modifier, Point, Target, TargetKind,
};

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
    /// Activate any platform consent needed for an already authorized grant.
    fn authorize(
        &mut self,
        _grant: &vanora_protocol::computer_use::Grant,
        _cancelled: &AtomicBool,
    ) -> Result<()> {
        Ok(())
    }

    /// Verify the platform authorization before using results cached under this grant.
    /// An error irrevocably closes the grant. A stale target should fail capture or input instead.
    fn validate_grant(&mut self, _grant: &vanora_protocol::computer_use::Grant) -> Result<()> {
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

    fn perform(
        &mut self,
        target: &Target,
        geometry: Geometry,
        input: &Input,
        cancelled: &AtomicBool,
    ) -> Result<()>;
    fn capabilities(&self) -> Capabilities;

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
