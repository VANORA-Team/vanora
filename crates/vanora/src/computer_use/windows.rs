//! Windows Graphics Capture and foreground input in an interactive login.

mod accessibility;
mod capture;
mod clipboard;
mod input;
mod listener;
#[cfg(test)]
mod native_tests;
mod picker;
mod session_watch;

pub use listener::listen_registered_windows_helper;

use std::{
    collections::hash_map::DefaultHasher,
    hash::{Hash, Hasher},
    mem::size_of,
    sync::atomic::AtomicBool,
};

use crate::protocol::computer_use::{
    Access, AccessibilityTree, Delivery, ErrorCode, Failure, Grant, Scope,
};
use anyhow::{Context, Result, anyhow, ensure};
use windows::{
    Win32::{
        Foundation::{CloseHandle, FILETIME, HANDLE, HWND, LPARAM, RECT},
        Graphics::{
            Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute},
            Gdi::{
                EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
            },
        },
        System::{
            StationsAndDesktops::{
                GetProcessWindowStation, GetThreadDesktop, GetUserObjectInformationW, UOI_IO,
                UOI_NAME,
            },
            Threading::{
                GetCurrentThreadId, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
            },
        },
        UI::{
            HiDpi::{
                DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
                SetThreadDpiAwarenessContext,
            },
            WindowsAndMessaging::{
                EnumWindows, GetSystemMetrics, GetWindowDisplayAffinity, GetWindowTextW,
                GetWindowThreadProcessId, IsIconic, IsWindowVisible, SM_CXVIRTUALSCREEN,
                SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
            },
        },
    },
    core::BOOL,
};

use crate::computer_use::{
    AccessibilitySnapshot, Backend, BackendInputFailure, Capabilities, Capture, Geometry, Input,
    Target, TargetKind, target_ids::TargetIds,
};
use session_watch::SessionWatch;

struct WindowsDesktop {
    held_input: input::HeldInput,
    session_watch: Option<SessionWatch>,
    target_ids: TargetIds,
    action_scope: Option<Scope>,
    clipboard_write: bool,
    accessibility: Option<accessibility::Snapshot>,
    picked: Option<picker::PickedCapture>,
    scoped_target: Option<ScopedTarget>,
}

struct ScopedTarget {
    id: String,
    native: Target,
}

pub(crate) fn connect() -> Result<Box<dyn Backend>> {
    interactive_desktop()?;
    capture::check_support()?;
    Ok(Box::new(WindowsDesktop {
        held_input: input::HeldInput::default(),
        session_watch: None,
        target_ids: TargetIds::default(),
        action_scope: None,
        clipboard_write: false,
        accessibility: None,
        picked: None,
        scoped_target: None,
    }))
}

impl WindowsDesktop {
    fn validate_desktop(&self) -> Result<()> {
        session_watch::validate(self.session_watch.as_ref())?;
        if let Some(picked) = &self.picked {
            picked.validate()?;
        }
        if let Some(scoped) = &self.scoped_target {
            Source::resolve_identity(&scoped.native)
                .context("The authorized Windows desktop source is no longer available")?;
        }
        Ok(())
    }

    fn scope_target(&self, scope: &Scope) -> Result<Option<ScopedTarget>, Failure> {
        let (target_id, kind) = match scope {
            Scope::Target { target_id } => (target_id, TargetKind::Window),
            Scope::Display { target_id } => (target_id, TargetKind::Display),
            Scope::TestDesktop => return Ok(None),
        };
        let unavailable = |_| {
            Failure::new(
                ErrorCode::TargetChanged,
                "The requested Windows desktop source is unknown or no longer available.",
            )
        };
        let native = self
            .target_ids
            .resolve(&Target {
                id: target_id.clone(),
                title: String::new(),
                kind,
            })
            .map_err(unavailable)?;
        Source::resolve_identity(&native).map_err(unavailable)?;
        Ok(Some(ScopedTarget {
            id: target_id.clone(),
            native,
        }))
    }

    fn perform_input(
        &mut self,
        target: &Target,
        geometry: Geometry,
        action: input::Action<'_>,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        let _dpi = PhysicalPixels::enter().map_err(target_unsafe)?;
        let native;
        let target = if let Some(picked) = &self.picked {
            picked.input_target(target).map_err(target_unsafe)?
        } else {
            native = self.target_ids.resolve(target).map_err(|error| {
                input_failure(ErrorCode::TargetChanged, error, Delivery::NotSent)
            })?;
            &native
        };
        input::perform(
            &mut self.held_input,
            self.session_watch.as_ref(),
            self.picked.as_ref(),
            target,
            geometry,
            action,
            cancelled,
        )
    }
}

impl Backend for WindowsDesktop {
    fn supports_native_selection(&self, _access: Access) -> bool {
        // Control still requires the user to choose a display with a verifiable identity.
        interactive_desktop().is_ok()
            && capture::check_support().is_ok()
            && picker::check_support().is_ok()
    }

    fn select_native_target(
        &mut self,
        access: Access,
        cancelled: &AtomicBool,
    ) -> Result<Target, Failure> {
        if self.session_watch.is_some() {
            return Err(Failure::new(
                ErrorCode::DesktopBusy,
                "Windows desktop authorization is already active.",
            ));
        }
        let watch = SessionWatch::start().map_err(|error| {
            Failure::new(
                ErrorCode::BackendUnavailable,
                format!("Could not watch the Windows desktop: {error:#}"),
            )
        })?;
        let picked = picker::PickedCapture::select(access, cancelled, &watch)?;
        let target = picked.target().clone();
        self.target_ids.clear();
        self.session_watch = Some(watch);
        self.picked = Some(picked);
        Ok(target)
    }

    fn authorize(&mut self, grant: &Grant, _cancelled: &AtomicBool) -> Result<()> {
        self.action_scope = None;
        self.clipboard_write = false;
        self.scoped_target = None;
        self.discard_accessibility_snapshot();
        if let Some(picked) = &self.picked {
            if !picked.permits(grant) {
                return Err(Failure::new(
                    ErrorCode::PermissionDenied,
                    "The grant does not match the Windows source selection.",
                )
                .into());
            }
            ensure!(
                self.session_watch.is_some(),
                "Windows picker desktop watcher is unavailable"
            );
        } else {
            let scoped_target = self.scope_target(&grant.scope)?;
            self.session_watch = None;
            self.session_watch = Some(SessionWatch::start()?);
            self.scoped_target = scoped_target;
        }
        self.validate_desktop()?;
        if grant.access == Access::Control {
            self.action_scope = Some(grant.scope.clone());
            self.clipboard_write = grant.clipboard_write;
        }
        Ok(())
    }

    fn validate_grant(&mut self, _grant: &Grant) -> Result<()> {
        self.validate_desktop()
    }

    fn targets(&mut self) -> Result<Vec<Target>> {
        self.validate_desktop()?;
        if let Some(picked) = &self.picked {
            return Ok(vec![picked.target().clone()]);
        }
        let _dpi = PhysicalPixels::enter()?;
        let mut targets = Vec::<Target>::new();
        let data = LPARAM(std::ptr::from_mut(&mut targets) as isize);
        // Both enumerations invoke their callbacks synchronously with the live vector.
        unsafe {
            EnumDisplayMonitors(None, None, Some(enumerate_monitor), data)
                .ok()
                .context("enumerate displays")?;
            EnumWindows(Some(enumerate_window), data).context("enumerate windows")?;
        }
        if let Some(scoped) = &self.scoped_target {
            // A temporarily hidden window may be omitted without invalidating its scope.
            return Ok(targets
                .into_iter()
                .filter(|target| target.kind == scoped.native.kind && target.id == scoped.native.id)
                .map(|mut target| {
                    target.id.clone_from(&scoped.id);
                    target
                })
                .collect());
        }
        Ok(self.target_ids.refresh(targets))
    }

    fn capture(&mut self, target: &Target) -> Result<Capture> {
        self.validate_desktop()?;
        let _dpi = PhysicalPixels::enter()?;
        if let Some(picked) = &self.picked {
            let frame = picked.capture(target)?;
            self.validate_desktop()?;
            return Ok(frame);
        }
        let target = self.target_ids.resolve(target)?;
        let source = Source::resolve(&target)?;
        let geometry = source.geometry()?;
        let image = capture::read(&source, geometry)?;
        session_watch::validate(self.session_watch.as_ref())?;
        ensure!(
            Source::resolve(&target)?.geometry()? == geometry,
            "target changed while Windows was capturing it"
        );
        Ok(Capture { image, geometry })
    }

    fn accessibility(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
    ) -> Result<AccessibilityTree, Failure> {
        accessibility::read(self, target, cancelled)
    }

    fn accessibility_snapshot(
        &mut self,
        target: &Target,
        cancelled: &AtomicBool,
    ) -> Result<AccessibilitySnapshot, Failure> {
        accessibility::snapshot(self, target, cancelled)
    }

    fn invoke_accessibility(
        &mut self,
        target: &Target,
        node_index: usize,
        cancelled: &AtomicBool,
    ) -> Result<(), BackendInputFailure> {
        accessibility::invoke(self, target, node_index, cancelled)
    }

    fn discard_accessibility_snapshot(&mut self) {
        self.accessibility = None;
    }

    fn perform(
        &mut self,
        target: &Target,
        geometry: Geometry,
        action: &Input,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        self.perform_input(target, geometry, input::Action::Input(action), cancelled)
    }

    fn clipboard_paste_supported(&self) -> bool {
        true
    }

    fn paste(
        &mut self,
        target: &Target,
        geometry: Geometry,
        text: &str,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        if !self.clipboard_write {
            return Err(input_failure(
                ErrorCode::PermissionDenied,
                anyhow!("This Windows desktop grant cannot write to the clipboard."),
                Delivery::NotSent,
            ));
        }
        self.perform_input(target, geometry, input::Action::Paste(text), cancelled)
    }

    fn capabilities(&self) -> Capabilities {
        if self.picked.is_some() && self.action_scope.is_none() {
            return Capabilities::default();
        }
        Capabilities {
            pointer: true,
            keyboard: true,
            text: true,
            clipboard_write: false,
            // SendInput targets the active desktop even when a window supplies the pixels.
            window_control: false,
        }
    }

    fn release(&mut self) -> Result<()> {
        self.held_input.release()
    }

    fn close(&mut self) -> Result<()> {
        let released = self.release();
        self.discard_accessibility_snapshot();
        self.action_scope = None;
        self.clipboard_write = false;
        self.picked = None;
        self.session_watch = None;
        self.scoped_target = None;
        self.target_ids.clear();
        released
    }
}

impl Drop for WindowsDesktop {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Source {
    Display(HMONITOR),
    Window {
        handle: HWND,
        identity: WindowIdentity,
    },
}

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
struct WindowIdentity {
    pid: u32,
    tid: u32,
    started: u64,
}

impl Source {
    fn resolve(target: &Target) -> Result<Self> {
        let source = Self::resolve_identity(target)?;
        if let Self::Window { handle, .. } = source {
            window_bounds(handle)?;
        }
        Ok(source)
    }

    fn resolve_identity(target: &Target) -> Result<Self> {
        let (handle, _) = target
            .id
            .split_once(':')
            .context("invalid Windows target ID")?;
        let handle = usize::from_str_radix(handle, 16).context("invalid Windows target handle")?;
        ensure!(handle != 0, "Windows target handle is null");
        let source = match target.kind {
            TargetKind::Display => Self::Display(HMONITOR(handle as _)),
            TargetKind::Window => {
                let handle = HWND(handle as _);
                Self::Window {
                    handle,
                    identity: window_identity(handle)?,
                }
            }
            TargetKind::Surface => {
                anyhow::bail!("Windows surface has no native window or display ID")
            }
        };
        ensure!(source.id()? == target.id, "Windows target identity changed");
        Ok(source)
    }

    fn id(self) -> Result<String> {
        match self {
            Self::Display(handle) => {
                let name = monitor_name(&monitor_info(handle)?);
                Ok(format!("{:x}:{name}", handle.0 as usize))
            }
            Self::Window { handle, identity } => Ok(format!(
                "{:x}:{}:{}:{}",
                handle.0 as usize, identity.pid, identity.tid, identity.started
            )),
        }
    }

    fn geometry(self) -> Result<Geometry> {
        let mut fingerprint = DefaultHasher::new();
        virtual_desktop().hash(&mut fingerprint);
        let bounds = match self {
            Self::Display(handle) => {
                let info = monitor_info(handle)?;
                handle.0.hash(&mut fingerprint);
                info.szDevice.hash(&mut fingerprint);
                info.monitorInfo.rcMonitor
            }
            Self::Window { handle, identity } => {
                ensure!(
                    window_identity(handle)? == identity,
                    "Windows window identity changed"
                );
                handle.0.hash(&mut fingerprint);
                identity.hash(&mut fingerprint);
                window_bounds(handle)?
            }
        };
        let width = u32::try_from(i64::from(bounds.right) - i64::from(bounds.left))?;
        let height = u32::try_from(i64::from(bounds.bottom) - i64::from(bounds.top))?;
        ensure!(width > 0 && height > 0, "Windows target has empty bounds");
        Ok(Geometry {
            x: bounds.left,
            y: bounds.top,
            width,
            height,
            revision: fingerprint.finish(),
        })
    }
}

fn monitor_info(handle: HMONITOR) -> Result<MONITORINFOEXW> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // MONITORINFOEXW begins with MONITORINFO, and cbSize requests the extended data.
    unsafe { GetMonitorInfoW(handle, std::ptr::from_mut(&mut info).cast::<MONITORINFO>()) }
        .ok()
        .context("read Windows display bounds")?;
    Ok(info)
}

fn monitor_name(info: &MONITORINFOEXW) -> String {
    from_wide(&info.szDevice)
}

unsafe extern "system" fn enumerate_monitor(
    handle: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> BOOL {
    let source = Source::Display(handle);
    if let Ok(info) = monitor_info(handle)
        && let Ok(id) = source.id()
    {
        // EnumDisplayMonitors supplies the vector for the duration of this callback.
        let targets = unsafe { &mut *(data.0 as *mut Vec<Target>) };
        targets.push(Target {
            id,
            title: monitor_name(&info),
            kind: TargetKind::Display,
        });
    }
    BOOL(1)
}

unsafe extern "system" fn enumerate_window(handle: HWND, data: LPARAM) -> BOOL {
    let mut name = [0; 512];
    let length = unsafe { GetWindowTextW(handle, &mut name) };
    if length > 0
        && window_bounds(handle).is_ok()
        && let Ok(identity) = window_identity(handle)
    {
        let source = Source::Window { handle, identity };
        if let Ok(id) = source.id() {
            // EnumWindows supplies the vector for the duration of this callback.
            let targets = unsafe { &mut *(data.0 as *mut Vec<Target>) };
            targets.push(Target {
                id,
                title: from_wide(&name),
                kind: TargetKind::Window,
            });
        }
    }
    BOOL(1)
}

fn from_wide(text: &[u16]) -> String {
    String::from_utf16_lossy(
        &text[..text
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(text.len())],
    )
}

fn window_identity(handle: HWND) -> Result<WindowIdentity> {
    let mut pid = 0;
    let tid = unsafe { GetWindowThreadProcessId(handle, Some(&mut pid)) };
    ensure!(pid != 0 && tid != 0, "Windows window no longer exists");
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
        .context("identify Windows window process")?;
    let mut started = FILETIME::default();
    let mut exited = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    let result =
        unsafe { GetProcessTimes(process, &mut started, &mut exited, &mut kernel, &mut user) };
    let _ = unsafe { CloseHandle(process) };
    result.context("read Windows window process creation time")?;
    let started = (u64::from(started.dwHighDateTime) << 32) | u64::from(started.dwLowDateTime);
    Ok(WindowIdentity { pid, tid, started })
}

fn window_bounds(handle: HWND) -> Result<RECT> {
    ensure!(
        unsafe { IsWindowVisible(handle).as_bool() && !IsIconic(handle).as_bool() },
        "Windows window is hidden or minimized"
    );
    let mut cloaked = 0_u32;
    unsafe {
        DwmGetWindowAttribute(
            handle,
            DWMWA_CLOAKED,
            std::ptr::from_mut(&mut cloaked).cast(),
            size_of::<u32>() as u32,
        )
    }
    .context("check Windows window visibility")?;
    ensure!(cloaked == 0, "Windows window is cloaked");
    let mut affinity = 0;
    if unsafe { GetWindowDisplayAffinity(handle, &mut affinity) }.is_ok() {
        ensure!(affinity == 0, "Windows prevents capturing this window");
    }
    let mut bounds = RECT::default();
    unsafe {
        DwmGetWindowAttribute(
            handle,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            std::ptr::from_mut(&mut bounds).cast(),
            size_of::<RECT>() as u32,
        )
    }
    .context("read Windows window bounds")?;
    Ok(bounds)
}

fn geometry_rect(geometry: Geometry) -> Option<RECT> {
    Some(RECT {
        left: geometry.x,
        top: geometry.y,
        right: geometry.x.checked_add(geometry.width.try_into().ok()?)?,
        bottom: geometry.y.checked_add(geometry.height.try_into().ok()?)?,
    })
}

fn intersection(first: RECT, second: RECT) -> Option<RECT> {
    let result = RECT {
        left: first.left.max(second.left),
        top: first.top.max(second.top),
        right: first.right.min(second.right),
        bottom: first.bottom.min(second.bottom),
    };
    (result.left < result.right && result.top < result.bottom).then_some(result)
}

fn display_contains_window(display: Geometry, bounds: RECT) -> bool {
    geometry_rect(display).and_then(|display| intersection(display, bounds)) == Some(bounds)
}

fn interactive_desktop() -> Result<()> {
    let station = unsafe { GetProcessWindowStation() }.context("read Windows window station")?;
    ensure!(
        object_name(HANDLE(station.0))?.eq_ignore_ascii_case("WinSta0"),
        "Windows desktop helper needs an interactive user login"
    );
    let desktop =
        unsafe { GetThreadDesktop(GetCurrentThreadId()) }.context("read Windows desktop")?;
    ensure!(
        object_name(HANDLE(desktop.0))?.eq_ignore_ascii_case("Default"),
        "Windows desktop helper is not on the user desktop"
    );
    let mut receives_input = BOOL(0);
    unsafe {
        GetUserObjectInformationW(
            HANDLE(desktop.0),
            UOI_IO,
            Some(std::ptr::from_mut(&mut receives_input).cast()),
            size_of::<BOOL>() as u32,
            None,
        )
    }
    .context("check whether the Windows desktop is active")?;
    ensure!(
        receives_input.as_bool(),
        "Windows desktop is locked, inactive, or disconnected"
    );
    Ok(())
}

fn object_name(handle: HANDLE) -> Result<String> {
    let mut name = [0_u16; 256];
    unsafe {
        GetUserObjectInformationW(
            handle,
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )
    }
    .context("read Windows desktop object name")?;
    Ok(from_wide(&name))
}

fn virtual_desktop() -> [i32; 4] {
    unsafe {
        [
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        ]
    }
}

struct PhysicalPixels(DPI_AWARENESS_CONTEXT);

impl PhysicalPixels {
    fn enter() -> Result<Self> {
        let previous =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        ensure!(
            !previous.0.is_null(),
            "could not enable physical-pixel Windows coordinates"
        );
        Ok(Self(previous))
    }
}

impl Drop for PhysicalPixels {
    fn drop(&mut self) {
        let _ = unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

fn input_failure(code: ErrorCode, error: anyhow::Error, delivery: Delivery) -> anyhow::Error {
    BackendInputFailure {
        error: Failure::new(code, format!("{error:#}")),
        delivery,
    }
    .into()
}

fn target_unsafe(error: anyhow::Error) -> anyhow::Error {
    input_failure(ErrorCode::TargetUnsafe, error, Delivery::NotSent)
}

fn input_cancelled(delivery: Delivery) -> anyhow::Error {
    input_failure(
        ErrorCode::Cancelled,
        anyhow!("Windows desktop operation was cancelled"),
        delivery,
    )
}
