use std::{
    cell::RefCell,
    sync::{Mutex, atomic::AtomicBool, mpsc},
    thread,
    time::{Duration, Instant},
};

use crate::protocol::computer_use::{
    Access, ActResult, Action, ActionOutcome, Button, Crop, Delivery, ErrorCode, Failure, Frame,
    Grant, Reply, Request, Scope, SessionState, TypeMethod,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use windows::{
    Win32::{
        Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::{
            Dwm::DwmFlush,
            Gdi::{
                BeginPaint, ClientToScreen, CreateSolidBrush, DeleteObject, EndPaint,
                EnumDisplayMonitors, FillRect, HDC, HMONITOR, MONITOR_DEFAULTTONULL,
                MonitorFromPoint, MonitorFromWindow, PAINTSTRUCT, UpdateWindow,
            },
        },
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{GetAsyncKeyState, GetKeyState, SetFocus, VK_CONTROL, VK_F2},
            WindowsAndMessaging::{
                BN_CLICKED, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow,
                DispatchMessageW, ES_PASSWORD, GetClientRect, GetCursorPos, GetForegroundWindow,
                GetWindowRect, GetWindowTextW, HMENU, IsIconic, MONITORINFOF_PRIMARY, MSG,
                PM_REMOVE, PeekMessageW, RegisterClassW, SW_MINIMIZE, SW_RESTORE, SW_SHOW,
                SWP_NOACTIVATE, SWP_NOZORDER, SetForegroundWindow, SetWindowPos, SetWindowTextW,
                ShowWindow, TranslateMessage, UnregisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE,
                WM_COMMAND, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE,
                WM_MOUSEWHEEL, WM_PAINT, WNDCLASSW, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_POPUP,
                WS_VISIBLE,
            },
        },
    },
    core::{BOOL, HSTRING, PCWSTR, w},
};

use super::{Input, PhysicalPixels, TargetKind, connect, from_wide, monitor_info};
use crate::desktop::{Backend, Capture, DesktopSession, Modifier, Point, Target};

static NATIVE_DESKTOP: Mutex<()> = Mutex::new(());
const SHORTCUT_LABEL: &str = "Vanora Ctrl+F2 received";
const COORDINATE_FIXTURE_INSET: i32 = 32;
const MARKER_WIDTH: i32 = 320;
const MARKER_HEIGHT: i32 = 240;

thread_local! {
    static FIXTURE_INVOKE: RefCell<Option<(HWND, mpsc::Sender<()>)>> =
        const { RefCell::new(None) };
}

#[derive(Debug, Eq, PartialEq)]
enum PointerEvent {
    Press((i32, i32)),
    Drag((i32, i32)),
    Release((i32, i32)),
    VerticalWheel(i16),
    HorizontalWheel(i16),
}

#[test]
#[ignore = "requires an unlocked, dedicated Windows test desktop and sends input to its fixture window"]
fn captures_and_types_into_a_native_window() {
    let _desktop = NATIVE_DESKTOP.lock().unwrap();
    let title = format!("Vanora native fixture {}", std::process::id());
    let (ready, startup) = mpsc::sync_channel(1);
    let (stop, stopped) = mpsc::channel();
    let (pointer_messages, pointer_events) = mpsc::channel();
    let window_thread = thread::spawn({
        let title = title.clone();
        move || run_editor(&title, ready, stopped, pointer_messages)
    });
    let handle = HWND(startup.recv_timeout(Duration::from_secs(3)).unwrap() as _);

    let mut desktop = connect().unwrap();
    let target = desktop
        .targets()
        .unwrap()
        .into_iter()
        .find(|target| target.kind == TargetKind::Window && target.title == title)
        .expect("native fixture was not enumerated");
    let before = desktop.capture(&target).unwrap();
    assert_eq!(before.image.width(), before.geometry.width);
    assert_eq!(before.image.height(), before.geometry.height);
    assert_eq!(
        unsafe { GetForegroundWindow() }.0,
        handle.0,
        "fixture window needs foreground focus"
    );
    desktop
        .perform(
            &target,
            before.geometry,
            &Input::Type {
                text: "视觉验收".to_owned(),
            },
            &AtomicBool::new(false),
        )
        .unwrap();

    wait_for_editor_text(handle, "视觉验收");
    let after = wait_for_editor_frame(desktop.as_mut(), &target, &before);

    desktop
        .perform(
            &target,
            after.geometry,
            &Input::Keypress {
                key: "F2".to_owned(),
                modifiers: vec![Modifier::Ctrl],
                hold_ms: 30,
            },
            &AtomicBool::new(false),
        )
        .unwrap();
    wait_for_editor_text(handle, SHORTCUT_LABEL);
    let shortcut = wait_for_editor_frame(desktop.as_mut(), &target, &after);

    let geometry = shortcut.geometry;
    let [start, end] = gesture_points(handle).unwrap();
    let frame_point = |(x, y): (i32, i32)| Point {
        x: (x - geometry.x).try_into().unwrap(),
        y: (y - geometry.y).try_into().unwrap(),
    };
    desktop
        .perform(
            &target,
            geometry,
            &Input::Drag {
                path: vec![frame_point(start), frame_point(end)],
            },
            &AtomicBool::new(false),
        )
        .unwrap();
    let next_pointer = || {
        pointer_events
            .recv_timeout(Duration::from_secs(2))
            .expect("fixture did not receive the expected pointer input")
    };
    assert_eq!(next_pointer(), PointerEvent::Press(start));
    assert_eq!(next_pointer(), PointerEvent::Drag(end));
    assert_eq!(next_pointer(), PointerEvent::Release(end));

    desktop
        .perform(
            &target,
            geometry,
            &Input::Scroll {
                point: frame_point(end),
                delta_x: -3,
                delta_y: 2,
            },
            &AtomicBool::new(false),
        )
        .unwrap();
    let wheels = [next_pointer(), next_pointer()];
    assert!(
        wheels.contains(&PointerEvent::VerticalWheel(-240)),
        "{wheels:?}"
    );
    assert!(
        wheels.contains(&PointerEvent::HorizontalWheel(-360)),
        "{wheels:?}"
    );

    drop(stop);
    window_thread.join().unwrap().unwrap();
}

#[test]
#[ignore = "requires an unlocked, dedicated Windows test desktop and overwrites its clipboard"]
fn pastes_unicode_into_a_native_window() -> Result<()> {
    let _desktop = NATIVE_DESKTOP.lock().unwrap();
    let title = format!("Vanora clipboard fixture {}", std::process::id());
    let (ready, startup) = mpsc::sync_channel(1);
    let (stop, stopped) = mpsc::channel();
    let (pointer_messages, _pointer_events) = mpsc::channel();
    let window_thread = thread::spawn({
        let title = title.clone();
        move || run_editor(&title, ready, stopped, pointer_messages)
    });
    let handle = HWND(startup.recv_timeout(Duration::from_secs(3))? as _);

    let cancelled = AtomicBool::new(false);
    let desktop_session_id = "windows-clipboard-fixture".to_owned();
    let mut backend = connect()?;
    let grant = Grant {
        desktop_session_id: desktop_session_id.clone(),
        access: Access::Control,
        scope: Scope::TestDesktop,
        clipboard_write: true,
        max_image_width: 640,
        max_image_height: 480,
    };
    backend.authorize(&grant, &cancelled)?;
    let target = backend
        .targets()?
        .into_iter()
        .find(|target| target.kind == TargetKind::Window && target.title == title)
        .context("native clipboard fixture was not enumerated")?;
    let (mut desktop, _) = DesktopSession::open(backend, grant)?;
    let selection = desktop.execute(
        Request::Select {
            desktop_session_id: desktop_session_id.clone(),
            target_id: target.id,
        },
        &cancelled,
    );
    let Reply::Session {
        session,
        frame: Some(frame),
    } = selection
    else {
        bail!("expected a frame of the Windows clipboard fixture, got {selection:?}");
    };
    assert!(session.capabilities.clipboard_write);
    let pasted = "剪贴板粘贴 🧪";
    let action = desktop.execute(
        Request::Act {
            desktop_session_id,
            frame_id: frame.frame_id,
            actions: vec![Action::Type {
                text: pasted.to_owned(),
                method: TypeMethod::Paste,
            }],
            observe_after: false,
        },
        &cancelled,
    );
    let Reply::Act { result } = action else {
        bail!("expected a Windows paste result, got {action:?}");
    };
    assert_eq!(result.outcome, ActionOutcome::Completed, "{result:?}");
    assert_eq!(result.delivery, Delivery::Sent);
    wait_for_editor_text(handle, pasted);

    drop(stop);
    window_thread.join().unwrap()
}

fn wait_for_editor_text(window: HWND, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let mut text = [0_u16; 128];
        unsafe { GetWindowTextW(window, &mut text) };
        if from_wide(&text).contains(expected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "fixture never showed {expected:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn wait_for_editor_frame(
    backend: &mut dyn Backend,
    target: &Target,
    previous: &Capture,
) -> Capture {
    // The editor can report its new text before that change appears in the capture pool.
    // A row with several changed pixels also excludes a caret blink.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let frame = backend.capture(target).expect("capture the native editor");
        if frame
            .image
            .rows()
            .zip(previous.image.rows())
            .any(|(new, old)| new.zip(old).filter(|(new, old)| new != old).take(8).count() == 8)
        {
            return frame;
        }
        assert!(
            Instant::now() < deadline,
            "the native editor did not visibly change"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
#[ignore = "requires an unlocked, dedicated Windows test desktop and moves and clicks its fixture windows"]
fn maps_scaled_and_cropped_frames_to_real_windows_pointer_input() -> Result<()> {
    exercise_coordinate_fixture(false)
}

#[test]
#[ignore = "requires a dedicated unlocked Windows desktop with two monitors at different effective DPI"]
fn maps_frames_after_moving_between_windows_dpi_scales() -> Result<()> {
    exercise_coordinate_fixture(true)
}

#[test]
#[ignore = "requires a dedicated unlocked Windows desktop and minimizes and closes its fixture window"]
fn scoped_window_survives_minimizing_and_revokes_when_destroyed() -> Result<()> {
    let _desktop = NATIVE_DESKTOP.lock().unwrap();
    let title = format!(
        "Vanora Windows scoped lifetime fixture {}",
        std::process::id()
    );
    let (ready, startup) = mpsc::sync_channel(1);
    let (stop, stopped) = mpsc::channel();
    let (pointer_messages, _pointer_events) = mpsc::channel();
    let fixture = thread::spawn({
        let title = title.clone();
        move || run_editor(&title, ready, stopped, pointer_messages)
    });
    let window = HWND(startup.recv_timeout(Duration::from_secs(3))? as _);
    let mut backend = connect()?;
    let selected = backend
        .targets()?
        .into_iter()
        .find(|target| target.kind == TargetKind::Window && target.title == title)
        .context("native scoped fixture window was not enumerated")?;
    let id = "windows-scoped-window-lifetime";
    let grant = Grant {
        desktop_session_id: id.into(),
        scope: Scope::Target {
            target_id: selected.id.clone(),
        },
        access: Access::Observe,
        clipboard_write: false,
        max_image_width: 320,
        max_image_height: 240,
    };
    let cancelled = AtomicBool::new(false);
    for scope in [
        Scope::Target {
            target_id: "unknown".into(),
        },
        Scope::Display {
            target_id: selected.id.clone(),
        },
    ] {
        let failure = backend
            .authorize(
                &Grant {
                    scope,
                    ..grant.clone()
                },
                &cancelled,
            )
            .expect_err("an unknown or wrong-kind scoped source must not be authorized")
            .downcast::<Failure>()?;
        assert_eq!(failure.code, ErrorCode::TargetChanged);
    }
    backend.authorize(&grant, &cancelled)?;
    let (mut desktop, first) = DesktopSession::open(backend, grant)?;
    let Reply::Session {
        frame: Some(first), ..
    } = first
    else {
        bail!("scoped fixture did not produce an initial native PNG");
    };
    assert_eq!(first.mime_type, "image/png");
    let status = Request::Status {
        desktop_session_id: id.into(),
    };
    let targets = Request::Targets {
        desktop_session_id: id.into(),
    };
    let observe = Request::Observe {
        desktop_session_id: id.into(),
        crop: None,
    };

    let _ = unsafe { ShowWindow(window, SW_MINIMIZE) };
    assert!(unsafe { IsIconic(window).as_bool() });
    assert!(matches!(desktop.execute(status.clone(), &cancelled),
        Reply::Session { session, .. } if session.state == SessionState::Active));
    assert!(matches!(desktop.execute(targets.clone(), &cancelled),
        Reply::Targets { targets } if targets.is_empty()));
    assert!(matches!(desktop.execute(observe.clone(), &cancelled),
        Reply::Error { error } if error.code == ErrorCode::CaptureUnavailable));
    assert!(matches!(desktop.execute(status.clone(), &cancelled),
        Reply::Session { session, .. } if session.state == SessionState::Paused));

    let _ = unsafe { ShowWindow(window, SW_RESTORE) };
    assert!(!unsafe { IsIconic(window).as_bool() });
    assert!(matches!(desktop.execute(targets, &cancelled),
        Reply::Targets { targets } if targets == [selected]));
    let restored = observation_frame(desktop.execute(observe.clone(), &cancelled))?;
    assert_ne!(first.frame_id, restored.frame_id);

    stop.send(())?;
    fixture.join().expect("scoped Windows fixture panicked")?;
    assert!(matches!(desktop.execute(status, &cancelled),
        Reply::Session { session, frame: None } if session.state == SessionState::Closed
            && session.target.is_none()));
    assert!(matches!(desktop.execute(observe, &cancelled),
        Reply::Error { error } if error.code == ErrorCode::SessionClosed));
    Ok(())
}

fn exercise_coordinate_fixture(verify_mixed_dpi: bool) -> Result<()> {
    let _desktop = NATIVE_DESKTOP.lock().unwrap();
    let _dpi = PhysicalPixels::enter()?;
    let title = format!("Vanora coordinate fixture {}", std::process::id());
    let (ready, startup) = mpsc::sync_channel(1);
    let (stop, stopped) = mpsc::channel();
    let (pointer_messages, pointer_events) = mpsc::channel();
    let (switch_focus, focus_switches) = mpsc::channel();
    let window_thread = thread::spawn({
        let title = title.clone();
        move || run_marker_fixture(&title, ready, stopped, pointer_messages, focus_switches)
    });
    let (window, other, origin) = startup.recv_timeout(Duration::from_secs(3))?;
    let window = HWND(window as _);
    let other = HWND(other as _);
    focus_fixture(window)?;
    let mixed_dpi = verify_mixed_dpi
        .then(|| mixed_dpi_placements(window, origin))
        .transpose()?;

    let desktop_session_id = "windows-coordinate-fixture".to_owned();
    let cancelled = AtomicBool::new(false);
    let mut backend = connect()?;
    let target = backend
        .targets()?
        .into_iter()
        .find(|target| target.kind == TargetKind::Window && target.title == title)
        .context("native coordinate fixture was not enumerated")?;
    let grant = Grant {
        desktop_session_id: desktop_session_id.clone(),
        access: Access::Control,
        scope: Scope::TestDesktop,
        clipboard_write: false,
        max_image_width: 160,
        max_image_height: 120,
    };
    backend.authorize(&grant, &cancelled)?;
    let (mut desktop, _) = DesktopSession::open(backend, grant)?;
    let selected = desktop.execute(
        Request::Select {
            desktop_session_id: desktop_session_id.clone(),
            target_id: target.id,
        },
        &cancelled,
    );
    let Reply::Session {
        frame: Some(full), ..
    } = selected
    else {
        bail!("expected a frame of the native coordinate fixture, got {selected:?}");
    };

    let observe = |desktop: &mut DesktopSession, crop| {
        desktop.execute(
            Request::Observe {
                desktop_session_id: desktop_session_id.clone(),
                crop,
            },
            &cancelled,
        )
    };
    let click = |desktop: &mut DesktopSession, frame: &Frame, x, y| -> Result<ActResult> {
        let reply = desktop.execute(
            Request::Act {
                desktop_session_id: desktop_session_id.clone(),
                frame_id: frame.frame_id.clone(),
                actions: vec![Action::Click {
                    x,
                    y,
                    button: Button::Left,
                    count: 1,
                }],
                observe_after: false,
            },
            &cancelled,
        );
        let Reply::Act { result } = reply else {
            bail!("expected an input result, got {reply:?}");
        };
        Ok(result)
    };
    let expect_click = |result: ActResult, expected_at| -> Result<()> {
        assert_eq!(result.outcome, ActionOutcome::Completed, "{result:?}");
        assert_eq!(result.delivery, Delivery::Sent);
        assert_eq!(
            pointer_events.recv_timeout(Duration::from_secs(2))?,
            PointerEvent::Press(expected_at)
        );
        assert_eq!(
            pointer_events.recv_timeout(Duration::from_secs(2))?,
            PointerEvent::Release(expected_at)
        );
        Ok(())
    };
    let expect_rejection = |result: ActResult, code| -> Result<()> {
        assert_eq!(result.outcome, ActionOutcome::Failed, "{result:?}");
        assert_eq!(result.delivery, Delivery::NotSent);
        assert_eq!(
            result
                .error
                .context("expected a native input rejection")?
                .code,
            code
        );
        assert_eq!(
            pointer_events.recv_timeout(Duration::from_millis(150)),
            Err(mpsc::RecvTimeoutError::Timeout)
        );
        Ok(())
    };

    let verify_scaled_and_cropped_markers =
        |desktop: &mut DesktopSession, full: Frame, origin: POINT| -> Result<()> {
            assert_eq!((full.width, full.height), (160, 120));
            assert_frame_pixel(&full, 40, 32, [0xd8, 0x29, 0x23])?;
            assert_frame_pixel(&full, 116, 83, [0x22, 0x48, 0xd4])?;
            expect_click(
                click(desktop, &full, 40, 32)?,
                (origin.x + 81, origin.y + 65),
            )?;
            let full = observation_frame(observe(desktop, None))?;
            let crop = observation_frame(observe(
                desktop,
                Some(Crop {
                    frame_id: full.frame_id,
                    x: 100,
                    y: 65,
                    width: 40,
                    height: 40,
                }),
            ))?;
            assert_eq!((crop.width, crop.height), (120, 120));
            assert_frame_pixel(&crop, 49, 55, [0x22, 0x48, 0xd4])?;
            expect_click(
                click(desktop, &crop, 49, 55)?,
                (origin.x + 233, origin.y + 167),
            )
        };
    verify_scaled_and_cropped_markers(&mut desktop, full, origin)?;

    let old = observation_frame(observe(&mut desktop, None))?;
    let moved = POINT {
        x: origin.x + 24,
        y: origin.y + 16,
    };
    unsafe {
        SetWindowPos(
            window,
            None,
            moved.x,
            moved.y,
            384,
            256,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )?;
        DwmFlush()?;
    }
    expect_rejection(click(&mut desktop, &old, 40, 32)?, ErrorCode::FrameStale)?;
    let resized = observation_frame(observe(&mut desktop, None))?;
    assert_eq!((resized.width, resized.height), (160, 106));
    assert_frame_pixel(&resized, 33, 26, [0xd8, 0x29, 0x23])?;
    expect_click(
        click(&mut desktop, &resized, 33, 26)?,
        (moved.x + 80, moved.y + 64),
    )?;

    let old = observation_frame(observe(&mut desktop, None))?;
    let _ = unsafe { ShowWindow(window, SW_MINIMIZE) };
    assert!(
        unsafe { IsIconic(window).as_bool() },
        "fixture did not minimize"
    );
    expect_rejection(click(&mut desktop, &old, 33, 26)?, ErrorCode::TargetChanged)?;
    assert!(
        matches!(observe(&mut desktop, None), Reply::Error { error } if error.code == ErrorCode::CaptureUnavailable)
    );
    let _ = unsafe { ShowWindow(window, SW_RESTORE) };
    focus_fixture(window)?;
    let visible = observation_frame(observe(&mut desktop, None))?;
    let _ = unsafe { ShowWindow(other, SW_SHOW) };
    focus_fixture(other)?;
    expect_rejection(
        click(&mut desktop, &visible, 33, 26)?,
        ErrorCode::TargetUnsafe,
    )?;
    focus_fixture(window)?;

    let visible = observation_frame(observe(&mut desktop, None))?;
    expect_click(
        click(&mut desktop, &visible, 33, 26)?,
        (moved.x + 80, moved.y + 64),
    )?;
    verify_held_key_focus(window, other, &switch_focus, &cancelled)?;
    focus_fixture(window)?;

    if let Some((source, destination)) = mixed_dpi {
        assert_eq!(place_marker_fixture(window, source.origin)?, source);
        let old = observation_frame(observe(&mut desktop, None))?;
        assert_eq!((old.width, old.height), (160, 120));
        assert_eq!(
            place_marker_fixture(window, destination.origin)?,
            destination
        );
        focus_fixture(window)?;
        let mut before = POINT::default();
        unsafe { GetCursorPos(&mut before) }?;
        expect_rejection(click(&mut desktop, &old, 40, 32)?, ErrorCode::FrameStale)?;
        let mut after = POINT::default();
        unsafe { GetCursorPos(&mut after) }?;
        assert_eq!(after, before, "the old frame moved the Windows pointer");
        let fresh = observation_frame(observe(&mut desktop, None))?;
        verify_scaled_and_cropped_markers(&mut desktop, fresh, destination.origin)?;
        verify_display_keyboard_boundary(window, destination, &cancelled)?;
        eprintln!(
            "Windows coordinate fixture verified native clicks after moving from {} DPI at ({}, {}) to {} DPI at ({}, {})",
            source.dpi,
            source.origin.x,
            source.origin.y,
            destination.dpi,
            destination.origin.x,
            destination.origin.y,
        );
    }

    desktop.close()?;
    drop(stop);
    window_thread.join().unwrap()?;
    Ok(())
}

fn observation_frame(reply: Reply) -> Result<Frame> {
    let Reply::Observation { frame } = reply else {
        bail!("expected a fresh frame of the native coordinate fixture, got {reply:?}");
    };
    Ok(frame)
}

fn assert_frame_pixel(frame: &Frame, x: u32, y: u32, expected: [u8; 3]) -> Result<()> {
    assert_eq!(frame.mime_type, "image/png");
    let image = image::load_from_memory(&STANDARD.decode(&frame.data)?)?.to_rgb8();
    assert_eq!(image.dimensions(), (frame.width, frame.height));
    let actual = image.get_pixel(x, y).0;
    assert!(
        actual
            .into_iter()
            .zip(expected)
            .all(|(actual, expected)| actual.abs_diff(expected) <= 5),
        "marker at ({x}, {y}) was {actual:?}, expected {expected:?}"
    );
    Ok(())
}

fn focus_fixture(window: HWND) -> Result<()> {
    let _ = unsafe { SetForegroundWindow(window) };
    let deadline = Instant::now() + Duration::from_secs(2);
    while unsafe { GetForegroundWindow() } != window {
        ensure!(
            Instant::now() < deadline,
            "native fixture did not become foreground"
        );
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn verify_held_key_focus(
    window: HWND,
    other: HWND,
    switch_focus: &mpsc::Sender<()>,
    cancelled: &AtomicBool,
) -> Result<()> {
    use super::{Source, display_contains_window, input, window_bounds};
    use crate::desktop::BackendInputFailure;

    let source = Source::Display(unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONULL) });
    let geometry = source.geometry()?;
    ensure!(
        display_contains_window(geometry, window_bounds(window)?)
            && display_contains_window(geometry, window_bounds(other)?),
        "both focus fixtures must fit on the authorized display"
    );
    let target = Target {
        id: source.id()?,
        title: "Windows focus test display".to_owned(),
        kind: TargetKind::Display,
    };
    let key = Input::Keypress {
        key: "F2".to_owned(),
        modifiers: Vec::new(),
        hold_ms: 4_000,
    };
    switch_focus.send(())?;
    let started = Instant::now();
    let mut held = input::HeldInput::default();
    let result = input::perform(
        &mut held,
        None,
        None,
        &target,
        geometry,
        input::Action::Input(&key),
        cancelled,
    );
    let pending_release = held.has_pending_releases();
    held.release()?;
    let interrupted = result
        .expect_err("the held key must stop when focus switches to the second window")
        .downcast::<BackendInputFailure>()?;
    assert_eq!(unsafe { GetForegroundWindow() }, other);
    assert_eq!(interrupted.error.code, ErrorCode::TargetUnsafe);
    assert_eq!(interrupted.delivery, Delivery::Unknown);
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(!pending_release);
    let deadline = Instant::now() + Duration::from_secs(1);
    while unsafe { GetAsyncKeyState(i32::from(VK_F2.0)) } < 0 {
        ensure!(
            Instant::now() < deadline,
            "Windows still holds the fixture key"
        );
        thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}

fn verify_display_keyboard_boundary(
    window: HWND,
    placement: MarkerPlacement,
    cancelled: &AtomicBool,
) -> Result<()> {
    use super::{Source, input};
    use crate::desktop::BackendInputFailure;

    let source = Source::Display(placement.monitor);
    let geometry = source.geometry()?;
    let target = Target {
        id: source.id()?,
        title: "Windows mixed-DPI test display".to_owned(),
        kind: TargetKind::Display,
    };
    let key = Input::Keypress {
        key: "F2".to_owned(),
        modifiers: Vec::new(),
        hold_ms: 0,
    };
    let press = || {
        input::perform(
            &mut input::HeldInput::default(),
            None,
            None,
            &target,
            geometry,
            input::Action::Input(&key),
            cancelled,
        )
    };
    press()?;

    // Keep most of the foreground window on this display while crossing its left edge.
    let moved = place_marker_fixture(
        window,
        POINT {
            x: geometry.x - COORDINATE_FIXTURE_INSET,
            y: placement.origin.y,
        },
    )?;
    assert_eq!(moved.monitor, placement.monitor);
    focus_fixture(window)?;
    let rejected = press()
        .expect_err("display-scoped keyboard input reached a window outside the selected bounds")
        .downcast::<BackendInputFailure>()?;
    assert_eq!(rejected.error.code, ErrorCode::TargetUnsafe);
    assert_eq!(rejected.delivery, Delivery::NotSent);
    Ok(())
}

fn coordinate_fixture_work_area(areas: impl IntoIterator<Item = (RECT, bool)>) -> Option<RECT> {
    areas
        .into_iter()
        .filter(|(area, _)| fits_coordinate_fixture(area))
        .max_by_key(|(area, primary)| {
            let negative =
                area.left < -COORDINATE_FIXTURE_INSET || area.top < -COORDINATE_FIXTURE_INSET;
            (negative, *primary)
        })
        .map(|(area, _)| area)
}

fn fits_coordinate_fixture(area: &RECT) -> bool {
    area.right - area.left >= 608 && area.bottom - area.top >= 320
}

fn fixture_origin(area: RECT) -> POINT {
    POINT {
        x: area.left + COORDINATE_FIXTURE_INSET,
        y: area.top + COORDINATE_FIXTURE_INSET,
    }
}

fn monitor_work_areas() -> Result<Vec<(RECT, bool)>> {
    let mut areas = Vec::new();
    let data = LPARAM(std::ptr::from_mut(&mut areas) as isize);
    unsafe { EnumDisplayMonitors(None, None, Some(collect_work_area), data) }
        .ok()
        .context("enumerate fixture monitor work areas")?;
    Ok(areas)
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct MarkerPlacement {
    origin: POINT,
    monitor: HMONITOR,
    dpi: u32,
}

fn place_marker_fixture(window: HWND, origin: POINT) -> Result<MarkerPlacement> {
    unsafe {
        // Keep the marker positions in physical pixels while the window's effective DPI changes.
        SetWindowPos(
            window,
            None,
            origin.x,
            origin.y,
            MARKER_WIDTH,
            MARKER_HEIGHT,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )?;
        DwmFlush()?;
    }
    let mut bounds = RECT::default();
    unsafe { GetWindowRect(window, &mut bounds) }.context("read placed Windows fixture bounds")?;
    ensure!(
        bounds.left == origin.x
            && bounds.top == origin.y
            && bounds.right - bounds.left == MARKER_WIDTH
            && bounds.bottom - bounds.top == MARKER_HEIGHT,
        "Windows coordinate fixture did not reach the requested physical bounds: {bounds:?}"
    );
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONULL) };
    let dpi = unsafe { GetDpiForWindow(window) };
    ensure!(
        !monitor.is_invalid() && dpi > 0,
        "Windows coordinate fixture has no active monitor or effective DPI"
    );
    Ok(MarkerPlacement {
        origin,
        monitor,
        dpi,
    })
}

fn mixed_dpi_placements(window: HWND, origin: POINT) -> Result<(MarkerPlacement, MarkerPlacement)> {
    let source = place_marker_fixture(window, origin)?;
    for (area, _) in monitor_work_areas()? {
        if !fits_coordinate_fixture(&area) {
            continue;
        }
        let candidate = fixture_origin(area);
        let monitor = unsafe { MonitorFromPoint(candidate, MONITOR_DEFAULTTONULL) };
        if monitor.is_invalid() || monitor == source.monitor {
            continue;
        }
        // Read effective DPI from the same PerMonitorV2 window on each real display.
        let destination = place_marker_fixture(window, candidate)?;
        if destination.monitor == monitor && destination.dpi != source.dpi {
            assert_eq!(place_marker_fixture(window, origin)?, source);
            return Ok((source, destination));
        }
    }
    bail!(
        "the Windows mixed-DPI smoke test requires two monitor work areas of at least 608×320 pixels with different effective DPI"
    )
}

#[test]
fn coordinate_fixture_prefers_a_usable_negative_origin() {
    let primary = RECT {
        left: 0,
        top: 0,
        right: 608,
        bottom: 320,
    };
    let left = RECT {
        left: -640,
        right: 0,
        ..primary
    };
    let upper = RECT {
        top: -320,
        bottom: 0,
        ..primary
    };
    let too_small = RECT { left: -607, ..left };
    let right = RECT {
        left: 608,
        right: 1216,
        ..primary
    };
    assert_eq!(
        coordinate_fixture_work_area([(primary, true)]),
        Some(primary)
    );
    assert_eq!(
        coordinate_fixture_work_area([(primary, true), (left, false)]),
        Some(left)
    );
    assert_eq!(
        coordinate_fixture_work_area([(upper, false), (primary, true)]),
        Some(upper)
    );
    assert_eq!(
        coordinate_fixture_work_area([(too_small, false), (right, false), (primary, true)]),
        Some(primary)
    );
    assert_eq!(
        coordinate_fixture_work_area([(too_small, true), (right, false)]),
        Some(right)
    );
    assert_eq!(coordinate_fixture_work_area([(too_small, false)]), None);
}

fn run_marker_fixture(
    title: &str,
    ready: mpsc::SyncSender<(usize, usize, POINT)>,
    stopped: mpsc::Receiver<()>,
    pointer_messages: mpsc::Sender<PointerEvent>,
    focus_switches: mpsc::Receiver<()>,
) -> Result<()> {
    let _dpi = PhysicalPixels::enter()?;
    let work = coordinate_fixture_work_area(monitor_work_areas()?).context(
        "native coordinate fixture needs a monitor work area of at least 608×320 pixels",
    )?;
    let origin = fixture_origin(work);
    eprintln!(
        "Windows coordinate fixture screen origin ({}, {})",
        origin.x, origin.y
    );
    let instance = HINSTANCE(unsafe { GetModuleHandleW(None) }?.0);
    let class = w!("VanoraCoordinateFixtureWindow");
    let window_class = WNDCLASSW {
        hInstance: instance,
        lpszClassName: class,
        lpfnWndProc: Some(marker_window_proc),
        ..Default::default()
    };
    ensure!(
        unsafe { RegisterClassW(&window_class) } != 0,
        "register coordinate fixture class"
    );
    let title = HSTRING::from(title);
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            &title,
            WS_POPUP | WS_VISIBLE,
            origin.x,
            origin.y,
            MARKER_WIDTH,
            MARKER_HEIGHT,
            None,
            None,
            Some(instance),
            None,
        )
    }?;
    let other = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            w!("Vanora foreground fixture"),
            WS_POPUP,
            origin.x + 430,
            origin.y,
            120,
            100,
            None,
            None,
            Some(instance),
            None,
        )
    }?;
    let _ = unsafe { SetForegroundWindow(window) };
    let _ = unsafe { UpdateWindow(window) };
    unsafe { DwmFlush()? };
    if ready
        .send((window.0 as usize, other.0 as usize, origin))
        .is_ok()
    {
        pump_messages(window, stopped, Some(&pointer_messages), |message| {
            if message.message == WM_KEYDOWN
                && message.wParam.0 == usize::from(VK_F2.0)
                && focus_switches.try_recv().is_ok()
            {
                let _ = unsafe { SetForegroundWindow(other) };
                return true;
            }
            false
        });
    }
    unsafe {
        DestroyWindow(other)?;
        DestroyWindow(window)?;
    }
    unsafe { UnregisterClassW(class, Some(instance)) }.context("unregister the coordinate fixture")
}

unsafe extern "system" fn collect_work_area(
    monitor: HMONITOR,
    _: HDC,
    _: *mut RECT,
    data: LPARAM,
) -> BOOL {
    if let Ok(info) = monitor_info(monitor) {
        // EnumDisplayMonitors calls back synchronously while the fixture's vector is live.
        let work_areas = unsafe { &mut *(data.0 as *mut Vec<(RECT, bool)>) };
        let monitor = info.monitorInfo;
        work_areas.push((monitor.rcWork, monitor.dwFlags & MONITORINFOF_PRIMARY != 0));
    }
    BOOL(1)
}

unsafe extern "system" fn marker_window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message != WM_PAINT {
        return unsafe { DefWindowProcW(window, message, wparam, lparam) };
    }
    let mut paint = PAINTSTRUCT::default();
    let dc = unsafe { BeginPaint(window, &mut paint) };
    let mut bounds = RECT::default();
    let _ = unsafe { GetClientRect(window, &mut bounds) };
    for (rect, color) in [
        (bounds, COLORREF(0x00f0f0f0)),
        (
            RECT {
                left: 68,
                top: 53,
                right: 94,
                bottom: 77,
            },
            COLORREF(0x002329d8),
        ),
        (
            RECT {
                left: 220,
                top: 154,
                right: 246,
                bottom: 180,
            },
            COLORREF(0x00d44822),
        ),
    ] {
        let brush = unsafe { CreateSolidBrush(color) };
        let _ = unsafe { FillRect(dc, &rect, brush) };
        let _ = unsafe { DeleteObject(brush.into()) };
    }
    let _ = unsafe { EndPaint(window, &paint) };
    LRESULT(0)
}

#[test]
#[ignore = "requires an unlocked, dedicated Windows test desktop and Windows UI Automation"]
fn reads_only_visible_labels_from_the_authorized_window() -> Result<()> {
    let _desktop = NATIVE_DESKTOP.lock().unwrap();
    let title = format!("Vanora UIA fixture {}", std::process::id());
    let (ready, startup) = mpsc::sync_channel(1);
    let (stop, stopped) = mpsc::channel();
    let window_thread = thread::spawn({
        let title = title.clone();
        move || run_accessibility_fixture(&title, ready, stopped, None)
    });
    startup.recv_timeout(Duration::from_secs(3))?;

    let mut backend = connect()?;
    let target = backend
        .targets()?
        .into_iter()
        .find(|target| target.kind == TargetKind::Window && target.title == title)
        .context("native UIA fixture was not enumerated")?;
    let grant = Grant {
        desktop_session_id: "windows-uia-fixture".to_owned(),
        access: Access::Observe,
        scope: Scope::Target {
            target_id: target.id,
        },
        clipboard_write: false,
        max_image_width: 700,
        max_image_height: 500,
    };
    let cancelled = AtomicBool::new(false);
    backend.authorize(&grant, &cancelled)?;
    let (mut desktop, _) = DesktopSession::open(backend, grant.clone())?;
    let observation = desktop.execute(
        Request::Accessibility {
            desktop_session_id: grant.desktop_session_id,
        },
        &cancelled,
    );
    let Reply::Accessibility { tree, .. } = observation else {
        anyhow::bail!("fixture did not return the expected UIA observation: {observation:?}");
    };
    assert!(!tree.nodes.iter().any(|node| node.role == "edit"));
    let texts = tree
        .nodes
        .iter()
        .flat_map(|node| [node.label.as_deref(), node.text.as_deref()])
        .flatten()
        .collect::<Vec<_>>();
    assert!(texts.contains(&"Vanora visible UIA fixture label"));
    for excluded in [
        "private-uia-fixture-value",
        "hidden-uia-fixture-label",
        "outside-uia-fixture-label",
    ] {
        assert!(!texts.iter().any(|text| text.contains(excluded)));
    }
    desktop.close()?;

    drop(stop);
    window_thread.join().unwrap()?;
    Ok(())
}

#[test]
#[ignore = "requires an unlocked, dedicated Windows test desktop and invokes its fixture button"]
fn invokes_a_native_button_once_from_its_scoped_snapshot() -> Result<()> {
    let _desktop = NATIVE_DESKTOP.lock().unwrap();
    let title = format!("Vanora UIA invoke fixture {}", std::process::id());
    let (ready, startup) = mpsc::sync_channel(1);
    let (stop, stopped) = mpsc::channel();
    let (click, clicked) = mpsc::channel();
    let window_thread = thread::spawn({
        let title = title.clone();
        move || run_accessibility_fixture(&title, ready, stopped, Some(click))
    });
    let handle = HWND(startup.recv_timeout(Duration::from_secs(3))? as _);
    ensure!(
        unsafe { GetForegroundWindow() } == handle,
        "the native UIA invoke fixture must be in the foreground"
    );

    let mut backend = connect()?;
    let target = backend
        .targets()?
        .into_iter()
        .find(|target| target.kind == TargetKind::Window && target.title == title)
        .context("native UIA invoke fixture was not enumerated")?;
    let desktop_session_id = "windows-uia-invoke-fixture".to_owned();
    let grant = Grant {
        desktop_session_id: desktop_session_id.clone(),
        access: Access::Control,
        scope: Scope::TestDesktop,
        clipboard_write: false,
        max_image_width: 700,
        max_image_height: 500,
    };
    let cancelled = AtomicBool::new(false);
    backend.authorize(&grant, &cancelled)?;
    let (mut desktop, _) = DesktopSession::open(backend, grant)?;
    ensure!(
        matches!(
            desktop.execute(
                Request::Select {
                    desktop_session_id: desktop_session_id.clone(),
                    target_id: target.id
                },
                &cancelled,
            ),
            Reply::Session { .. },
        ),
        "select the native UIA invoke fixture"
    );
    let observed = desktop.execute(
        Request::Accessibility {
            desktop_session_id: desktop_session_id.clone(),
        },
        &cancelled,
    );
    let Reply::AccessibilityInteractive {
        snapshot_id,
        tree,
        invokable,
    } = observed
    else {
        anyhow::bail!("fixture should offer a native default action: {observed:?}");
    };
    let button = invokable
        .iter()
        .find(|entry| {
            tree.nodes[entry.node_index].label.as_deref() == Some("Invoke native fixture button")
        })
        .context("the native fixture button has no default action")?;
    let request = Request::Invoke {
        desktop_session_id,
        snapshot_id,
        element_id: button.element_id.clone(),
        observe_after: false,
    };
    let invoked = desktop.execute(request.clone(), &cancelled);
    ensure!(
        matches!(&invoked, Reply::Act { result } if result.delivery == Delivery::Sent && result.completed_actions == 1),
        "native UIA invoke was not delivered: {invoked:?}"
    );
    clicked
        .recv_timeout(Duration::from_secs(3))
        .context("the native button did not receive BN_CLICKED")?;
    ensure!(
        matches!(
            desktop.execute(request, &cancelled),
            Reply::Act { result } if result.delivery == Delivery::NotSent
        ),
        "the consumed native element reference must not dispatch again"
    );
    assert_eq!(
        clicked.recv_timeout(Duration::from_millis(250)),
        Err(mpsc::RecvTimeoutError::Timeout)
    );
    desktop.close()?;

    drop(stop);
    window_thread.join().unwrap()?;
    Ok(())
}

fn gesture_points(window: HWND) -> Result<[(i32, i32); 2]> {
    let _dpi = PhysicalPixels::enter()?;
    let mut client = RECT::default();
    unsafe { GetClientRect(window, &mut client) }.context("read the fixture client area")?;
    ensure!(
        client.right >= 4 && client.bottom >= 4,
        "fixture client area is too small"
    );
    // The visible WGC frame includes the caption, whose height varies with DPI.
    let mut start = POINT {
        x: client.right / 4,
        y: client.bottom / 4,
    };
    let mut end = POINT {
        x: client.right * 3 / 4,
        y: client.bottom * 3 / 4,
    };
    unsafe {
        ClientToScreen(window, &mut start).ok()?;
        ClientToScreen(window, &mut end).ok()?;
    }
    Ok([(start.x, start.y), (end.x, end.y)])
}

fn run_editor(
    title: &str,
    ready: mpsc::SyncSender<usize>,
    stopped: mpsc::Receiver<()>,
    pointer_messages: mpsc::Sender<PointerEvent>,
) -> Result<()> {
    let _dpi = PhysicalPixels::enter()?;
    let window = fixture_window(w!("EDIT"), title, 164, None)?;
    let _ = unsafe { SetForegroundWindow(window) };
    let _ = unsafe { SetFocus(Some(window)) };
    if ready.send(window.0 as usize).is_ok() {
        pump_messages(window, stopped, Some(&pointer_messages), |message| {
            if message.message == WM_KEYDOWN
                && message.wParam.0 == usize::from(VK_F2.0)
                && unsafe { GetKeyState(i32::from(VK_CONTROL.0)) } < 0
            {
                unsafe { SetWindowTextW(window, &HSTRING::from(SHORTCUT_LABEL)) }.unwrap();
                return true;
            }
            false
        });
    }
    unsafe { DestroyWindow(window) }.context("close native Windows test editor")
}

fn run_accessibility_fixture(
    title: &str,
    ready: mpsc::SyncSender<usize>,
    stopped: mpsc::Receiver<()>,
    invoked: Option<mpsc::Sender<()>>,
) -> Result<()> {
    let _dpi = PhysicalPixels::enter()?;
    let instance = HINSTANCE(unsafe { GetModuleHandleW(None) }?.0);
    let class = w!("VanoraUiaFixtureWindow");
    let window_class = WNDCLASSW {
        hInstance: instance,
        lpszClassName: class,
        lpfnWndProc: Some(fixture_window_proc),
        ..Default::default()
    };
    ensure!(
        unsafe { RegisterClassW(&window_class) } != 0,
        "register native UIA fixture container class"
    );
    let window = fixture_window(class, title, 224, Some(instance))?;
    let outside = fixture_window(class, "outside-uia-fixture-label", 120, Some(instance))?;
    for (class, text, style, top) in [
        (
            w!("STATIC"),
            w!("Vanora visible UIA fixture label"),
            WS_CHILD | WS_VISIBLE,
            20,
        ),
        (
            w!("EDIT"),
            w!("private-uia-fixture-value"),
            WS_CHILD | WS_VISIBLE | WINDOW_STYLE(ES_PASSWORD as u32),
            60,
        ),
        (w!("STATIC"), w!("hidden-uia-fixture-label"), WS_CHILD, 100),
    ] {
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class,
                text,
                style,
                16,
                top,
                252,
                24,
                Some(window),
                None,
                None,
                None,
            )
        }
        .context("create native Windows UIA fixture control")?;
    }
    if let Some(invoked) = invoked {
        let button = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                w!("BUTTON"),
                w!("Invoke native fixture button"),
                WS_CHILD | WS_VISIBLE,
                16,
                111,
                252,
                31,
                Some(window),
                Some(HMENU(1usize as _)),
                None,
                None,
            )
        }
        .context("create the native fixture button")?;
        let _ = FIXTURE_INVOKE.with(|handler| handler.replace(Some((button, invoked))));
    }
    let _ = unsafe { SetForegroundWindow(window) };
    if ready.send(window.0 as usize).is_ok() {
        pump_messages(window, stopped, None, |_| false);
    }
    let _ = FIXTURE_INVOKE.with(|handler| handler.take());
    unsafe { DestroyWindow(outside) }.context("close the other native Windows test window")?;
    unsafe { DestroyWindow(window) }.context("close native Windows UIA test window")?;
    unsafe { UnregisterClassW(class, Some(instance)) }
        .context("unregister native UIA fixture class")
}

unsafe extern "system" fn fixture_window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if message == WM_COMMAND && u32::from((wparam.0 >> 16) as u16) == BN_CLICKED {
        FIXTURE_INVOKE.with(|handler| {
            if let Some((button, sender)) = handler.borrow().as_ref()
                && *button == HWND(lparam.0 as _)
            {
                let _ = sender.send(());
            }
        });
    }
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

fn fixture_window(
    class: PCWSTR,
    title: &str,
    height: i32,
    instance: Option<HINSTANCE>,
) -> Result<HWND> {
    let title = HSTRING::from(title);
    unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            &title,
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            400,
            height,
            None,
            None,
            instance,
            None,
        )
    }
    .context("create native Windows test window")
}

fn pump_messages(
    window: HWND,
    stopped: mpsc::Receiver<()>,
    pointer_messages: Option<&mpsc::Sender<PointerEvent>>,
    mut consume: impl FnMut(&MSG) -> bool,
) {
    let mut message = MSG::default();
    while let Err(mpsc::TryRecvError::Empty) = stopped.try_recv() {
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() } {
            if message.hwnd == window {
                if consume(&message) {
                    continue;
                }
                if let Some(pointer_messages) = pointer_messages
                    && let Some(event) = pointer_event(&message)
                {
                    let _ = pointer_messages.send(event);
                }
            }
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn pointer_event(message: &MSG) -> Option<PointerEvent> {
    const MK_LBUTTON: usize = 0x0001;

    let position = (message.pt.x, message.pt.y);
    let wheel_delta = (message.wParam.0 >> 16) as i16;
    match message.message {
        WM_LBUTTONDOWN => Some(PointerEvent::Press(position)),
        WM_MOUSEMOVE if message.wParam.0 & MK_LBUTTON != 0 => Some(PointerEvent::Drag(position)),
        WM_LBUTTONUP => Some(PointerEvent::Release(position)),
        WM_MOUSEWHEEL => Some(PointerEvent::VerticalWheel(wheel_delta)),
        WM_MOUSEHWHEEL => Some(PointerEvent::HorizontalWheel(wheel_delta)),
        _ => None,
    }
}
