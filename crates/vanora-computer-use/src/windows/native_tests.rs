use std::{
    sync::{atomic::AtomicBool, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use windows::{
    Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::Gdi::ClientToScreen,
        UI::{
            Input::KeyboardAndMouse::SetFocus,
            WindowsAndMessaging::{
                CW_USEDEFAULT, CreateWindowExW, DestroyWindow, DispatchMessageW, GetClientRect,
                GetForegroundWindow, GetWindowTextW, MSG, PM_REMOVE, PeekMessageW,
                SetForegroundWindow, TranslateMessage, WINDOW_EX_STYLE, WM_LBUTTONDOWN,
                WM_LBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WS_OVERLAPPEDWINDOW,
                WS_VISIBLE,
            },
        },
    },
    core::{HSTRING, w},
};

use super::{Input, PhysicalPixels, TargetKind, connect, from_wide};
use crate::Point;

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
    let title = HSTRING::from(title);
    let window = unsafe {
        CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("EDIT"),
            &title,
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            400,
            164,
            None,
            None,
            None,
            None,
        )
    }
    .context("create native Windows test editor")?;
    let _ = unsafe { SetForegroundWindow(window) };
    let _ = unsafe { SetFocus(Some(window)) };
    if ready.send(window.0 as usize).is_ok() {
        let mut message = MSG::default();
        while let Err(mpsc::TryRecvError::Empty) = stopped.try_recv() {
            while unsafe { PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() } {
                if message.hwnd == window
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
    unsafe { DestroyWindow(window) }.context("close native Windows test editor")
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
