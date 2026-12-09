//! Records changes to the authorized Windows login while the helper is idle.

use std::{
    cell::OnceCell,
    os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{SyncSender, sync_channel},
    },
    thread::{self, JoinHandle},
};

use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::{HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, WAIT_OBJECT_0, WPARAM},
        System::{
            LibraryLoader::GetModuleHandleW,
            RemoteDesktop::{
                NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
                WTSUnRegisterSessionNotification,
            },
            Threading::{CreateEventW, INFINITE, SetEvent},
        },
        UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, HWND_MESSAGE, MSG,
            MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
            RegisterClassW, UnregisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_CLOSE, WM_QUIT,
            WM_WTSSESSION_CHANGE, WNDCLASSW,
        },
    },
    core::{PCWSTR, w},
};

use super::interactive_desktop;

const CLASS: PCWSTR = w!("VanoraDesktopSessionWatch");

thread_local! {
    static REVOKED: OnceCell<Arc<AtomicBool>> = const { OnceCell::new() };
}

pub(super) struct SessionWatch {
    revoked: Arc<AtomicBool>,
    stop: Arc<OwnedHandle>,
    worker: Option<JoinHandle<()>>,
    #[cfg(test)]
    window: HWND,
}

impl SessionWatch {
    pub(super) fn start() -> Result<Self> {
        let revoked = Arc::new(AtomicBool::new(false));
        let stop = unsafe { CreateEventW(None, true, false, None) }
            .context("create Windows session watcher stop event")?;
        let stop = Arc::new(unsafe { OwnedHandle::from_raw_handle(stop.0) });
        let (ready, started) = sync_channel(1);
        let worker = thread::Builder::new()
            .name("windows-desktop-session".to_owned())
            .spawn({
                let revoked = Arc::clone(&revoked);
                let stop = Arc::clone(&stop);
                move || watch_session(revoked, &stop, ready)
            })
            .context("start Windows session watcher")?;
        let started = started
            .recv()
            .context("Windows session watcher stopped during startup")
            .and_then(|result| result);
        let watch = Self {
            revoked,
            stop,
            worker: Some(worker),
            #[cfg(test)]
            window: HWND(started.as_ref().copied().unwrap_or_default() as _),
        };
        started?;
        Ok(watch)
    }

    fn validate(&self) -> Result<()> {
        interactive_desktop().inspect_err(|_| self.revoked.store(true, Ordering::Release))?;
        ensure!(
            !self.revoked.load(Ordering::Acquire),
            "Windows login changed after this desktop grant was authorized"
        );
        Ok(())
    }
}

impl Drop for SessionWatch {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take()
            && unsafe { SetEvent(HANDLE(self.stop.as_raw_handle())) }.is_ok()
        {
            let _ = worker.join();
        }
    }
}

fn watch_session(revoked: Arc<AtomicBool>, stop: &OwnedHandle, ready: SyncSender<Result<usize>>) {
    REVOKED.with(|cell| {
        cell.get_or_init(|| Arc::clone(&revoked));
    });
    let window = match NotificationWindow::start() {
        Ok(window) => window,
        Err(error) => {
            let _ = ready.send(Err(error));
            return;
        }
    };
    if ready.send(Ok(window.window.0 as usize)).is_ok() {
        // Pump sent and posted notifications even while the desktop worker is idle.
        let handles = [HANDLE(stop.as_raw_handle())];
        loop {
            let ready = unsafe {
                MsgWaitForMultipleObjectsEx(
                    Some(&handles),
                    INFINITE,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                )
            };
            if ready.0 != WAIT_OBJECT_0.0 + 1 {
                break;
            }
            let mut message = MSG::default();
            if unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE) }.as_bool() {
                if message.message == WM_QUIT {
                    break;
                }
                unsafe { DispatchMessageW(&message) };
            }
        }
    }
    revoked.store(true, Ordering::Release);
}

struct NotificationWindow {
    window: HWND,
    instance: HINSTANCE,
    registered: bool,
}

impl NotificationWindow {
    fn start() -> Result<Self> {
        let instance = HINSTANCE(unsafe { GetModuleHandleW(None) }?.0);
        let class = WNDCLASSW {
            hInstance: instance,
            lpszClassName: CLASS,
            lpfnWndProc: Some(window_proc),
            ..Default::default()
        };
        if unsafe { RegisterClassW(&class) } == 0 {
            return Err(windows::core::Error::from_thread())
                .context("register Windows session watcher");
        }
        let created = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE::default(),
                CLASS,
                None,
                WINDOW_STYLE::default(),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                Some(instance),
                None,
            )
        };
        let mut watch = match created {
            Ok(window) => Self {
                window,
                instance,
                registered: false,
            },
            Err(error) => {
                let _ = unsafe { UnregisterClassW(CLASS, Some(instance)) };
                return Err(error).context("create Windows session notification window");
            }
        };
        unsafe { WTSRegisterSessionNotification(watch.window, NOTIFY_FOR_THIS_SESSION) }
            .context("subscribe to Windows login changes")?;
        watch.registered = true;
        Ok(watch)
    }
}

impl Drop for NotificationWindow {
    fn drop(&mut self) {
        unsafe {
            if self.registered {
                let _ = WTSUnRegisterSessionNotification(self.window);
            }
            let _ = DestroyWindow(self.window);
            let _ = UnregisterClassW(CLASS, Some(self.instance));
        }
    }
}

pub(super) fn validate(watch: Option<&SessionWatch>) -> Result<()> {
    match watch {
        Some(watch) => watch.validate(),
        None => interactive_desktop(),
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if matches!(message, WM_WTSSESSION_CHANGE | WM_CLOSE) {
        let _ = REVOKED.try_with(|cell| {
            if let Some(revoked) = cell.get() {
                revoked.store(true, Ordering::Release);
            }
        });
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use std::{
        mem::size_of,
        time::{Duration, Instant},
    };

    use super::*;
    use crate::desktop::DesktopSession;
    use crate::protocol::computer_use::{
        Access, ErrorCode, Grant, Reply, Request, Scope, SessionState,
    };
    use windows::{
        Win32::{
            System::RemoteDesktop::{
                WTS_CURRENT_SESSION, WTS_SESSIONSTATE_LOCK, WTS_SESSIONSTATE_UNLOCK, WTSFreeMemory,
                WTSINFOEXW, WTSQuerySessionInformationW, WTSSessionInfoEx,
            },
            UI::WindowsAndMessaging::{PostMessageW, WTS_SESSION_LOCK, WTS_SESSION_UNLOCK},
        },
        core::PWSTR,
    };

    #[test]
    #[ignore = "requires an unlocked, interactive Windows desktop"]
    fn queued_lock_and_unlock_revoke_an_existing_grant() {
        let watch = SessionWatch::start().unwrap();
        watch.validate().unwrap();
        for event in [WTS_SESSION_LOCK, WTS_SESSION_UNLOCK] {
            unsafe {
                PostMessageW(
                    Some(watch.window),
                    WM_WTSSESSION_CHANGE,
                    WPARAM(event as usize),
                    LPARAM(0),
                )
            }
            .unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !watch.revoked.load(Ordering::Acquire) {
            assert!(
                Instant::now() < deadline,
                "notification window did not revoke the grant"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert!(watch.validate().is_err());
        assert!(watch.validate().is_err());
        drop(watch);
        SessionWatch::start().unwrap().validate().unwrap();
    }

    #[test]
    #[ignore = "requires a dedicated Windows desktop and an operator to lock and unlock it"]
    fn real_lock_and_unlock_revoke_an_existing_grant() -> Result<()> {
        let cancelled = AtomicBool::new(false);
        let open_grant = |id: &str| -> Result<DesktopSession> {
            let grant = Grant {
                desktop_session_id: id.to_owned(),
                scope: Scope::TestDesktop,
                access: Access::Control,
                clipboard_write: false,
                max_image_width: 320,
                max_image_height: 320,
            };
            let mut backend = super::super::connect()?;
            backend.authorize(&grant, &cancelled)?;
            let (session, reply) = DesktopSession::open(backend, grant)?;
            ensure!(
                matches!(reply, Reply::Session { session, frame: Some(_) }
                    if session.state == SessionState::Active),
                "the Windows desktop grant did not capture a frame"
            );
            Ok(session)
        };

        ensure!(
            session_lock_state()? == WTS_SESSIONSTATE_UNLOCK,
            "start the test from the unlocked Windows session"
        );
        let mut previous = open_grant("before-lock")?;
        eprintln!(
            "Press Win+L, keep it locked for at least two seconds, then unlock the same Windows session."
        );

        wait_for("timed out waiting for the operator to lock Windows", || {
            Ok(session_lock_state()? == WTS_SESSIONSTATE_LOCK)
        })?;
        wait_for(
            "timed out waiting for the operator to unlock Windows",
            || Ok(session_lock_state()? == WTS_SESSIONSTATE_UNLOCK),
        )?;
        // Leave the grant idle until the desktop is usable again so the background watcher must
        // revoke it even without a request while the session is locked.
        wait_for(
            "the unlocked Windows desktop did not become interactive",
            || Ok(interactive_desktop().is_ok()),
        )?;

        let desktop_session_id = previous.desktop_session_id().to_owned();
        let reply = previous.execute(
            Request::Observe {
                desktop_session_id: desktop_session_id.clone(),
                crop: None,
            },
            &cancelled,
        );
        ensure!(
            matches!(reply, Reply::Error { error }
                if error.code == ErrorCode::SessionClosed
                    && error.message.contains("Windows login changed after this desktop grant was authorized")),
            "the session watcher did not close the old grant after the lock and unlock"
        );
        let reply = previous.execute(Request::Status { desktop_session_id }, &cancelled);
        ensure!(
            matches!(reply, Reply::Session { session, frame: None }
                if session.state == SessionState::Closed),
            "the old Windows desktop grant did not stay closed"
        );
        open_grant("after-unlock")?.close()?;
        Ok(())
    }

    fn wait_for(message: &str, mut condition: impl FnMut() -> Result<bool>) -> Result<()> {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !condition()? {
            ensure!(Instant::now() < deadline, "{message}");
            thread::sleep(Duration::from_millis(50));
        }
        Ok(())
    }

    fn session_lock_state() -> Result<u32> {
        let mut buffer = PWSTR::null();
        let mut bytes = 0;
        unsafe {
            WTSQuerySessionInformationW(
                None,
                WTS_CURRENT_SESSION,
                WTSSessionInfoEx,
                &mut buffer,
                &mut bytes,
            )
        }
        .context("query current Windows session state")?;
        ensure!(!buffer.is_null(), "Windows session state buffer is empty");
        let info = (bytes as usize >= size_of::<WTSINFOEXW>())
            .then(|| unsafe { buffer.0.cast::<WTSINFOEXW>().read_unaligned() });
        unsafe { WTSFreeMemory(buffer.0.cast()) };
        let info = info.context("Windows session state buffer is incomplete")?;
        ensure!(info.Level == 1, "unexpected Windows session state level");
        Ok(unsafe { info.Data.WTSInfoExLevel1.SessionFlags } as u32)
    }
}
