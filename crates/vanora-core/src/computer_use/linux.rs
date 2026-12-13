//! Linux desktop capture and input.

mod wayland;
mod x11;

use crate::computer_use::Backend;
use anyhow::Result;

pub(crate) fn connect(display: Option<&str>) -> Result<Box<dyn Backend>> {
    if display.is_none()
        && (std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("XDG_SESSION_TYPE").is_some_and(|session| session == "wayland"))
    {
        return Ok(Box::new(wayland::WaylandBackend::connect()?));
    }
    Ok(Box::new(x11::X11Backend::connect(display)?))
}
