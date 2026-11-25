//! Linux desktop capture and input.

mod x11;

use anyhow::{Result, bail};

use crate::Backend;

pub(crate) fn connect(display: Option<&str>) -> Result<Box<dyn Backend>> {
    if display.is_none()
        && (std::env::var_os("WAYLAND_DISPLAY").is_some()
            || std::env::var_os("XDG_SESSION_TYPE").is_some_and(|session| session == "wayland"))
    {
        bail!("The graphical login uses Wayland. Select an explicit X11 test display.");
    }
    Ok(Box::new(x11::X11Backend::connect(display)?))
}
