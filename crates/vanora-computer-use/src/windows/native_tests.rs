use std::{
    cell::RefCell,
    sync::{Mutex, atomic::AtomicBool, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use vanora_protocol::computer_use::{Access, Delivery, Grant, Reply, Request, Scope};
use windows::{
    Win32::{
        Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM},
        Graphics::Gdi::ClientToScreen,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Input::KeyboardAndMouse::SetFocus,
            WindowsAndMessaging::{
                BN_CLICKED, CW_USEDEFAULT, CreateWindowExW, DefWindowProcW, DestroyWindow,
                DispatchMessageW, ES_PASSWORD, GetClientRect, GetForegroundWindow, GetWindowTextW,
                HMENU, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, SetForegroundWindow,
                TranslateMessage, UnregisterClassW, WINDOW_EX_STYLE, WINDOW_STYLE, WM_COMMAND,
                WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL,
                WNDCLASSW, WS_CHILD, WS_OVERLAPPEDWINDOW, WS_VISIBLE,
            },
        },
    },
    core::{HSTRING, PCWSTR, w},
};

use super::{Input, PhysicalPixels, TargetKind, connect, from_wide};
use crate::{DesktopSession, Point};

static NATIVE_DESKTOP: Mutex<()> = Mutex::new(());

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

    let mut text = [0_u16; 128];
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        unsafe { GetWindowTextW(handle, &mut text) };
        if from_wide(&text).contains("视觉验收") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fixture never received the injected Unicode text"
        );
        thread::sleep(Duration::from_millis(10));
    }
    let after = desktop.capture(&target).unwrap();
    assert_ne!(
        before.image, after.image,
        "the native window did not visibly change"
    );

    let geometry = after.geometry;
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
        pump_messages(window, stopped, Some(&pointer_messages));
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
        pump_messages(window, stopped, None);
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
) {
    let mut message = MSG::default();
    while let Err(mpsc::TryRecvError::Empty) = stopped.try_recv() {
        while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() } {
            if let Some(pointer_messages) = pointer_messages
                && message.hwnd == window
                && let Some(event) = pointer_event(&message)
            {
                let _ = pointer_messages.send(event);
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
