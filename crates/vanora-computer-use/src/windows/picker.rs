//! The Windows picker supplies the capture item and, on newer builds, its native identity.

use std::{
    ffi::c_void,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{TryRecvError, sync_channel},
    },
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use vanora_protocol::computer_use::{Access, ErrorCode, Failure, Grant, Scope};
use windows::{
    Foundation::TypedEventHandler,
    Graphics::Capture::{GraphicsCaptureItem, GraphicsCapturePicker},
    Win32::{
        Foundation::{E_ABORT, ERROR_CANCELLED, HWND, S_OK, WAIT_FAILED},
        Graphics::Gdi::HMONITOR,
        System::WinRT::{RO_INIT_SINGLETHREADED, RoInitialize, RoUninitialize},
        UI::{
            Shell::IInitializeWithWindow,
            WindowsAndMessaging::{
                CW_USEDEFAULT, CreateWindowExW, DestroyWindow, DispatchMessageW, IsWindow, MSG,
                MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW,
                QS_ALLINPUT, TranslateMessage, WM_QUIT, WS_CAPTION, WS_EX_TOOLWINDOW,
                WS_OVERLAPPED, WS_SYSMENU, WS_VISIBLE,
            },
        },
    },
    core::{Error, GUID, HRESULT, IUnknown, IUnknown_Vtbl, Interface, w},
};

use super::{
    Capture, PhysicalPixels, SessionWatch, Source, Target, TargetKind, capture, window_identity,
};

// Allow the helper to close the picker before the Core transport's open timeout.
const PICK_TIMEOUT: Duration = Duration::from_secs(100);
const CANCEL_POLL_MS: u32 = 25;

pub(super) struct PickedCapture {
    item: GraphicsCaptureItem,
    target: Target,
    native: Option<Target>,
    access: Access,
    closed: Arc<AtomicBool>,
    closed_token: i64,
}

impl PickedCapture {
    pub(super) fn select(
        access: Access,
        cancelled: &AtomicBool,
        watch: &SessionWatch,
    ) -> Result<Self, Failure> {
        check_selection(cancelled, watch)?;
        let _apartment = PickerApartment::enter().map_err(unavailable)?;
        let item = pick_item(cancelled, watch)?;
        check_selection(cancelled, watch)?;

        let _dpi = PhysicalPixels::enter().map_err(unavailable)?;
        let title = item
            .DisplayName()
            .map(|title| title.to_string_lossy())
            .ok()
            .filter(|title| !title.trim().is_empty())
            .unwrap_or_else(|| "Windows shared source".into());
        let native = native_source(&item).and_then(|(kind, source)| {
            Some(Target {
                id: source.id().ok()?,
                title: title.clone(),
                kind,
            })
        });
        let kind = native
            .as_ref()
            .map_or(TargetKind::Surface, |target| target.kind);
        if access == Access::Control && kind != TargetKind::Display {
            return Err(Failure::new(
                ErrorCode::CapabilityUnavailable,
                "Windows control requires choosing a display whose native identity the system picker provides.",
            ));
        }
        let target = Target {
            id: uuid::Uuid::new_v4().to_string(),
            title,
            kind,
        };
        let closed = Arc::new(AtomicBool::new(false));
        let ended = Arc::clone(&closed);
        let closed_token = item
            .Closed(&TypedEventHandler::new(move |_, _| {
                ended.store(true, Ordering::Release);
                Ok(())
            }))
            .context("watch the selected Windows source")
            .map_err(unavailable)?;
        let picked = Self {
            item,
            target,
            native,
            access,
            closed,
            closed_token,
        };
        check_selection(cancelled, watch)?;
        Ok(picked)
    }

    pub(super) fn target(&self) -> &Target {
        &self.target
    }

    pub(super) fn permits(&self, grant: &Grant) -> bool {
        self.access == grant.access
            && match (&grant.scope, self.target.kind) {
                (Scope::Display { target_id }, TargetKind::Display)
                | (Scope::Target { target_id }, TargetKind::Window | TargetKind::Surface) => {
                    target_id == &self.target.id
                }
                _ => false,
            }
    }

    pub(super) fn validate(&self) -> Result<()> {
        ensure!(
            !self.closed.load(Ordering::Acquire),
            "The Windows shared source has closed"
        );
        Ok(())
    }

    pub(super) fn input_target(&self, target: &Target) -> Result<&Target> {
        ensure!(
            self.access == Access::Control,
            "Windows picker grant is read-only"
        );
        self.native_target(target)?
            .filter(|target| target.kind == TargetKind::Display)
            .context("Windows picker has no native display identity for input")
    }

    pub(super) fn native_target(&self, target: &Target) -> Result<Option<&Target>> {
        ensure!(
            target == self.target(),
            "Windows target is outside the picked source"
        );
        self.validate()?;
        if let Some(native) = &self.native {
            let _apartment = capture::Apartment::enter()?;
            let (kind, source) = native_source(&self.item)
                .context("Windows picker source identity is unavailable")?;
            ensure!(
                kind == native.kind && source.id()? == native.id,
                "Windows picker source identity changed"
            );
        }
        Ok(self.native.as_ref())
    }

    pub(super) fn capture(&self, target: &Target) -> Result<Capture> {
        let geometry = self.native_geometry(target)?;
        let captured = capture::read_picked(
            &self.item,
            geometry.filter(|_| target.kind == TargetKind::Display),
        )?;
        ensure!(
            self.native_geometry(target)? == geometry,
            "Windows shared source changed while capturing it"
        );
        Ok(captured)
    }

    fn native_geometry(&self, target: &Target) -> Result<Option<super::Geometry>> {
        self.native_target(target)?
            .map(|target| Source::resolve(target)?.geometry())
            .transpose()
    }
}

impl Drop for PickedCapture {
    fn drop(&mut self) {
        let _apartment = capture::Apartment::enter();
        let _ = self.item.RemoveClosed(self.closed_token);
    }
}

pub(super) fn check_support() -> Result<()> {
    let _apartment = PickerApartment::enter()?;
    // The picker can be created and checked without an owner window or a selection request.
    create_picker()?;
    Ok(())
}

fn create_picker() -> Result<(GraphicsCapturePicker, IInitializeWithWindow)> {
    let picker = GraphicsCapturePicker::new().context("create the Windows sharing picker")?;
    let interop: IInitializeWithWindow = picker
        .cast()
        .context("get the Windows picker window interface")?;
    Ok((picker, interop))
}

fn pick_item(cancelled: &AtomicBool, watch: &SessionWatch) -> Result<GraphicsCaptureItem, Failure> {
    let owner = PickerWindow::create().map_err(unavailable)?;
    let (picker, interop) = create_picker().map_err(unavailable)?;
    unsafe { interop.Initialize(owner.0) }
        .context("attach the Windows sharing picker to its owner")
        .map_err(unavailable)?;
    let operation = picker
        .PickSingleItemAsync()
        .context("open the Windows sharing picker")
        .map_err(unavailable)?;
    let (selected, results) = sync_channel(1);
    let result = operation
        .when(move |result| {
            let _ = selected.try_send(result);
        })
        .context("subscribe to the Windows sharing picker result")
        .map_err(unavailable)
        .and_then(|()| {
            let deadline = Instant::now() + PICK_TIMEOUT;
            loop {
                check_selection(cancelled, watch)?;
                if Instant::now() >= deadline || !unsafe { IsWindow(Some(owner.0)) }.as_bool() {
                    return Err(selection_cancelled());
                }
                match results.try_recv() {
                    Ok(Ok(item)) => return Ok(item),
                    Ok(Err(error)) if picker_cancelled(&error) => return Err(selection_cancelled()),
                    Ok(Err(error)) => return Err(unavailable(error)),
                    Err(TryRecvError::Disconnected) => {
                        return Err(unavailable(
                            "the Windows sharing picker stopped unexpectedly",
                        ));
                    }
                    Err(TryRecvError::Empty) => pump_messages()?,
                }
            }
        });
    if result.is_err() {
        let _ = operation.Cancel();
    }
    let _ = operation.Close();
    result
}

fn check_selection(cancelled: &AtomicBool, watch: &SessionWatch) -> Result<(), Failure> {
    if cancelled.load(Ordering::Acquire) {
        return Err(selection_cancelled());
    }
    super::session_watch::validate(Some(watch)).map_err(|_| {
        Failure::new(
            ErrorCode::PermissionDenied,
            "The Windows login changed during source selection.",
        )
    })
}

fn picker_cancelled(error: &Error) -> bool {
    // A successfully dismissed picker returns a null item. windows-core projects it as Error::empty().
    let code = error.code();
    code == S_OK || code == E_ABORT || code == HRESULT::from_win32(ERROR_CANCELLED.0)
}

fn selection_cancelled() -> Failure {
    Failure::new(
        ErrorCode::Cancelled,
        "Windows source selection was cancelled.",
    )
}

fn unavailable(error: impl std::fmt::Display) -> Failure {
    Failure::new(
        ErrorCode::BackendUnavailable,
        format!("Windows sharing picker unavailable: {error}"),
    )
}

fn pump_messages() -> Result<(), Failure> {
    // A UI picker needs the STA's message pump even while the protocol waits for authorization.
    let ready = unsafe {
        MsgWaitForMultipleObjectsEx(None, CANCEL_POLL_MS, QS_ALLINPUT, MWMO_INPUTAVAILABLE)
    };
    if ready == WAIT_FAILED {
        return Err(unavailable(Error::from_thread()));
    }
    let mut message = MSG::default();
    if unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
        if message.message == WM_QUIT {
            return Err(selection_cancelled());
        }
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

struct PickerApartment;

impl PickerApartment {
    fn enter() -> Result<Self> {
        unsafe { RoInitialize(RO_INIT_SINGLETHREADED) }
            .context("initialize the Windows picker thread")?;
        Ok(Self)
    }
}

impl Drop for PickerApartment {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

struct PickerWindow(HWND);

impl PickerWindow {
    fn create() -> Result<Self> {
        // The picker needs a helper-owned top-level window even when the CLI started without a console.
        let handle = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("Vanora screen sharing"),
                WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_VISIBLE,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                360,
                120,
                None,
                None,
                None,
                None,
            )
        }
        .context("create the Windows picker owner window")?;
        Ok(Self(handle))
    }
}

impl Drop for PickerWindow {
    fn drop(&mut self) {
        let _ = unsafe { DestroyWindow(self.0) };
    }
}

// The Windows SDK declares these two newer interfaces in Windows.Graphics.Capture.Interop.h.
// They are optional QueryInterface results and are absent from the pinned windows crate projection.
#[repr(transparent)]
#[derive(Clone)]
struct WindowItemInterop(IUnknown);

unsafe impl Interface for WindowItemInterop {
    type Vtable = WindowItemInteropVtable;
    const IID: GUID = GUID::from_u128(0x38e4c48b_94e6_4c44_9cfa_968193316c0c);
}

#[repr(C)]
struct WindowItemInteropVtable {
    unknown: IUnknown_Vtbl,
    get_window: unsafe extern "system" fn(*mut c_void, *mut HWND) -> HRESULT,
}

#[repr(transparent)]
#[derive(Clone)]
struct MonitorItemInterop(IUnknown);

unsafe impl Interface for MonitorItemInterop {
    type Vtable = MonitorItemInteropVtable;
    const IID: GUID = GUID::from_u128(0x33274d14_a076_4048_8416_747e9b04db7b);
}

#[repr(C)]
struct MonitorItemInteropVtable {
    unknown: IUnknown_Vtbl,
    get_monitor: unsafe extern "system" fn(*mut c_void, *mut HMONITOR) -> HRESULT,
}

fn window_handle(item: &GraphicsCaptureItem) -> Option<HWND> {
    let interop: WindowItemInterop = item.cast().ok()?;
    let mut handle = HWND::default();
    unsafe { (interop.vtable().get_window)(interop.as_raw(), &mut handle) }
        .ok()
        .ok()?;
    (!handle.0.is_null()).then_some(handle)
}

fn monitor_handle(item: &GraphicsCaptureItem) -> Option<HMONITOR> {
    let interop: MonitorItemInterop = item.cast().ok()?;
    let mut handle = HMONITOR::default();
    unsafe { (interop.vtable().get_monitor)(interop.as_raw(), &mut handle) }
        .ok()
        .ok()?;
    (!handle.0.is_null()).then_some(handle)
}

fn native_source(item: &GraphicsCaptureItem) -> Option<(TargetKind, Source)> {
    if let Some(handle) = monitor_handle(item) {
        return Some((TargetKind::Display, Source::Display(handle)));
    }
    let handle = window_handle(item)?;
    let identity = window_identity(handle).ok()?;
    Some((TargetKind::Window, Source::Window { handle, identity }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::E_ACCESSDENIED;

    #[test]
    fn distinguishes_a_dismissed_picker_from_a_failed_picker() {
        assert!(picker_cancelled(&Error::empty()));
        assert!(picker_cancelled(&Error::from_hresult(E_ABORT)));
        assert!(picker_cancelled(&Error::from_hresult(HRESULT::from_win32(
            ERROR_CANCELLED.0
        ))));
        assert!(!picker_cancelled(&Error::from_hresult(E_ACCESSDENIED)));
    }
}
