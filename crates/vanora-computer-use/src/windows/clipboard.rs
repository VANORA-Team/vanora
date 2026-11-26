//! Write operation for the active Windows clipboard.

use std::mem::size_of_val;

use anyhow::{Context, Result, anyhow};
use vanora_protocol::computer_use::{Delivery, ErrorCode};
use windows::{
    Win32::{
        Foundation::{GlobalFree, HANDLE, HGLOBAL, HWND},
        System::{
            DataExchange::{
                CloseClipboard, EmptyClipboard, GetClipboardOwner, OpenClipboard, SetClipboardData,
            },
            Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock},
            Ole::CF_UNICODETEXT,
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WS_CHILD,
        },
    },
    core::{Error, PCWSTR, w},
};

use super::{input_failure, target_unsafe};

pub(super) fn write(text: &str, check_target: impl Fn() -> Result<()>) -> Result<OwnerWindow> {
    if text.contains('\0') {
        return Err(input_failure(
            ErrorCode::InvalidRequest,
            anyhow!("Windows clipboard text cannot contain NUL characters"),
            Delivery::NotSent,
        ));
    }
    let data = ClipboardText::encode(text).map_err(target_unsafe)?;
    let owner = OwnerWindow::new().map_err(target_unsafe)?;
    let lock = ClipboardLock::open(owner.0).map_err(target_unsafe)?;
    check_target()?;
    unsafe { EmptyClipboard() }
        .context("empty the Windows clipboard")
        .map_err(target_unsafe)?;

    // EmptyClipboard can notify the previous owner. Check again before transferring data.
    check_target()
        .and_then(|()| data.transfer())
        .and_then(|()| lock.close())
        .map_err(|_| changed(Delivery::NotSent))?;
    Ok(owner)
}

pub(super) fn changed(delivery: Delivery) -> anyhow::Error {
    let message = if delivery == Delivery::NotSent {
        "The Windows clipboard was modified before the paste shortcut could be sent."
    } else {
        "The Windows clipboard was modified and paste shortcut delivery could not be confirmed."
    };
    input_failure(ErrorCode::ClipboardChanged, anyhow!(message), delivery)
}

pub(super) struct OwnerWindow(HWND);

impl OwnerWindow {
    fn new() -> Result<Self> {
        // A message-only window gives EmptyClipboard an owner without affecting focus.
        let window = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                w!("STATIC"),
                PCWSTR::null(),
                WS_CHILD,
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .context("create the Windows clipboard owner window")?;
        Ok(Self(window))
    }

    pub(super) fn is_current(&self) -> bool {
        (unsafe { GetClipboardOwner() }).ok() == Some(self.0)
    }
}

impl Drop for OwnerWindow {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

struct ClipboardLock(bool);

impl ClipboardLock {
    fn open(owner: HWND) -> Result<Self> {
        unsafe { OpenClipboard(Some(owner)) }.context("open the Windows clipboard")?;
        Ok(Self(true))
    }

    fn close(mut self) -> Result<()> {
        unsafe { CloseClipboard() }.context("close the Windows clipboard")?;
        self.0 = false;
        Ok(())
    }
}

impl Drop for ClipboardLock {
    fn drop(&mut self) {
        if self.0 {
            let _ = unsafe { CloseClipboard() };
        }
    }
}

struct ClipboardText(HGLOBAL);

impl ClipboardText {
    fn encode(text: &str) -> Result<Self> {
        let units: Vec<u16> = text.encode_utf16().chain([0]).collect();
        let memory = Self(
            unsafe { GlobalAlloc(GMEM_MOVEABLE, size_of_val(units.as_slice())) }
                .context("allocate Windows Unicode clipboard data")?,
        );
        let buffer = unsafe { GlobalLock(memory.0) }.cast::<u16>();
        if buffer.is_null() {
            return Err(Error::from_thread()).context("lock Windows Unicode clipboard data");
        }
        unsafe { buffer.copy_from_nonoverlapping(units.as_ptr(), units.len()) };
        // The last unlock returns zero with no Win32 error.
        if let Err(error) = unsafe { GlobalUnlock(memory.0) }
            && error.code().0 != 0
        {
            return Err(error).context("unlock Windows Unicode clipboard data");
        }
        Ok(memory)
    }

    fn transfer(mut self) -> Result<()> {
        unsafe { SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(self.0.0))) }
            .context("write Windows Unicode clipboard data")?;
        self.0 = HGLOBAL::default();
        Ok(())
    }
}

impl Drop for ClipboardText {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { GlobalFree(Some(self.0)) };
        }
    }
}
