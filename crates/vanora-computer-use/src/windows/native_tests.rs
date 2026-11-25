use std::{
    sync::{atomic::AtomicBool, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use windows::{
    Win32::{
        Foundation::HWND,
        UI::{
            Input::KeyboardAndMouse::SetFocus,
            WindowsAndMessaging::{
                CW_USEDEFAULT, CreateWindowExW, DestroyWindow, DispatchMessageW,
                GetForegroundWindow, GetWindowTextW, MSG, PM_REMOVE, PeekMessageW,
                SetForegroundWindow, TranslateMessage, WINDOW_EX_STYLE, WS_OVERLAPPEDWINDOW,
                WS_VISIBLE,
            },
        },
    },
    core::{HSTRING, w},
};

use super::{Input, PhysicalPixels, TargetKind, connect, from_wide};

#[test]
#[ignore = "requires an unlocked, dedicated Windows test desktop and sends input to its fixture window"]
fn captures_and_types_into_a_native_window() {
    let title = format!("Vanora native fixture {}", std::process::id());
    let (ready, startup) = mpsc::sync_channel(1);
    let (stop, stopped) = mpsc::channel();
    let window_thread = thread::spawn({
        let title = title.clone();
        move || run_editor(&title, ready, stopped)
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

    drop(stop);
    window_thread.join().unwrap().unwrap();
}

fn run_editor(
    title: &str,
    ready: mpsc::SyncSender<usize>,
    stopped: mpsc::Receiver<()>,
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
