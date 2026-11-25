use super::*;
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    sync::Arc,
};
use x11rb::{
    protocol::xproto::{ConfigureWindowAux, CreateWindowAux, InputFocus, PropMode, WindowClass},
    wrapper::ConnectionExt as _,
};

struct Xvfb(Child);

impl Drop for Xvfb {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_display() -> Result<(Xvfb, String)> {
    let mut fixture = Xvfb(
        Command::new("Xvfb")
            .args([
                "-displayfd",
                "1",
                "-screen",
                "0",
                "320x240x24",
                "-nolisten",
                "tcp",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .context("start an isolated Xvfb display")?,
    );
    let mut number = String::new();
    BufReader::new(
        fixture
            .0
            .stdout
            .take()
            .context("Xvfb stdout is unavailable")?,
    )
    .read_line(&mut number)?;
    Ok((fixture, format!(":{}", number.trim().parse::<u16>()?)))
}

fn window(
    client: &RustConnection,
    parent: Window,
    title: &[u8],
    color: u32,
    x: i16,
) -> Result<Window> {
    let window = client.generate_id()?;
    client
        .create_window(
            0,
            window,
            parent,
            x,
            30,
            100,
            70,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new().background_pixel(color).event_mask(
                EventMask::KEY_PRESS | EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE,
            ),
        )?
        .check()?;
    client
        .change_property8(
            PropMode::REPLACE,
            window,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            title,
        )?
        .check()?;
    client.map_window(window)?.check()?;
    Ok(window)
}

fn position(x: u32, y: u32) -> Point {
    Point { x, y }
}

fn visible_target(backend: &mut X11Backend, title: &str) -> Result<Target> {
    backend
        .targets()?
        .into_iter()
        .find(|target| target.title == title)
        .context("target not found")
}

#[test]
#[ignore = "requires Xvfb on PATH"]
fn captures_real_window_pixels_and_controls_only_the_current_hit_target() -> Result<()> {
    let (_fixture, display) = start_display()?;
    let (client, screen) = RustConnection::connect(Some(&display))?;
    let root = client.setup().roots[screen].root;
    let red = window(&client, root, b"Red fixture", 0xe73112, 20)?;
    let mut backend = X11Backend::connect(Some(&display))?;
    let target = visible_target(&mut backend, "Red fixture")?;
    let capture = backend.capture(&target)?;
    assert_eq!(capture.image.dimensions(), (100, 70));
    assert_eq!(
        *capture.image.get_pixel(40, 40),
        Rgba([0xe7, 0x31, 0x12, 255])
    );

    let blue = window(&client, root, b"Blue occluder", 0x1231e7, 30)?;
    client
        .set_input_focus(InputFocus::PARENT, blue, x11rb::CURRENT_TIME)?
        .check()?;
    assert!(
        backend
            .perform(
                &target,
                capture.geometry,
                &Input::Click {
                    point: position(40, 40),
                    button: Button::Left,
                    count: 1
                },
                &AtomicBool::new(false),
            )
            .unwrap_err()
            .downcast_ref::<BackendInputFailure>()
            .is_some_and(|error| {
                error.error.code == ErrorCode::TargetUnsafe && error.delivery == Delivery::NotSent
            })
    );
    assert!(
        backend
            .perform(
                &target,
                capture.geometry,
                &Input::Type {
                    text: "x".to_owned()
                },
                &AtomicBool::new(false),
            )
            .unwrap_err()
            .downcast_ref::<BackendInputFailure>()
            .is_some_and(|error| {
                error.error.code == ErrorCode::TargetUnsafe && error.delivery == Delivery::NotSent
            })
    );

    client.destroy_window(blue)?.check()?;
    client
        .set_input_focus(InputFocus::PARENT, red, x11rb::CURRENT_TIME)?
        .check()?;
    backend.perform(
        &target,
        capture.geometry,
        &Input::Click {
            point: position(40, 40),
            button: Button::Left,
            count: 1,
        },
        &AtomicBool::new(false),
    )?;
    backend.perform(
        &target,
        capture.geometry,
        &Input::Type {
            text: "aB!".to_owned(),
        },
        &AtomicBool::new(false),
    )?;
    let mut did_click = false;
    let mut keys = Vec::new();
    while let Some(event) = client.poll_for_event()? {
        match event {
            Event::ButtonPress(button) if button.event == red => {
                assert_eq!((button.event_x, button.event_y), (40, 40));
                did_click = true;
            }
            Event::KeyPress(key) if key.event == red => keys.push(key),
            _ => {}
        }
    }
    assert!(did_click);
    assert_eq!(keys.len(), 5);
    assert!(!keys[0].state.contains(xproto::KeyButMask::SHIFT));
    assert!(keys[2].state.contains(xproto::KeyButMask::SHIFT));
    assert!(keys[4].state.contains(xproto::KeyButMask::SHIFT));

    client
        .configure_window(red, &ConfigureWindowAux::new().x(25))?
        .check()?;
    assert!(
        backend
            .perform(
                &target,
                capture.geometry,
                &Input::Move {
                    point: position(40, 40)
                },
                &AtomicBool::new(false),
            )
            .unwrap_err()
            .downcast_ref::<BackendInputFailure>()
            .is_some_and(|error| {
                error.error.code == ErrorCode::TargetChanged && error.delivery == Delivery::NotSent
            })
    );
    Ok(())
}

#[test]
#[ignore = "requires Xvfb on PATH"]
fn drag_and_scroll_reach_the_fixture_at_the_captured_coordinates() -> Result<()> {
    let (_fixture, display) = start_display()?;
    let (client, screen) = RustConnection::connect(Some(&display))?;
    let root = client.setup().roots[screen].root;
    let window = window(&client, root, b"Pointer fixture", 0x00ff00, 20)?;
    let mut backend = X11Backend::connect(Some(&display))?;
    let target = visible_target(&mut backend, "Pointer fixture")?;
    let capture = backend.capture(&target)?;
    let cancelled = AtomicBool::new(false);

    backend.perform(
        &target,
        capture.geometry,
        &Input::Drag {
            path: vec![position(17, 19), position(40, 30), position(66, 37)],
        },
        &cancelled,
    )?;
    backend.perform(
        &target,
        capture.geometry,
        &Input::Scroll {
            point: position(55, 25),
            delta_x: 1,
            delta_y: -1,
        },
        &cancelled,
    )?;

    let mut buttons = Vec::new();
    while let Some(event) = client.poll_for_event()? {
        match event {
            Event::ButtonPress(event) if event.event == window => {
                buttons.push((true, event.detail, event.event_x, event.event_y));
            }
            Event::ButtonRelease(event) if event.event == window => {
                buttons.push((false, event.detail, event.event_x, event.event_y));
            }
            _ => {}
        }
    }
    assert_eq!(
        buttons,
        [
            (true, 1, 17, 19),
            (false, 1, 66, 37),
            (true, 4, 55, 25),
            (false, 4, 55, 25),
            (true, 7, 55, 25),
            (false, 7, 55, 25),
        ]
    );
    Ok(())
}

#[test]
#[ignore = "requires Xvfb on PATH"]
fn cancellation_releases_every_key_held_by_the_helper() -> Result<()> {
    let (_fixture, display) = start_display()?;
    let (client, screen) = RustConnection::connect(Some(&display))?;
    let root = client.setup().roots[screen].root;
    let window = window(&client, root, b"Keyboard fixture", 0x00ff00, 20)?;
    client
        .set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)?
        .check()?;
    let mut backend = X11Backend::connect(Some(&display))?;
    let target = visible_target(&mut backend, "Keyboard fixture")?;
    let capture = backend.capture(&target)?;
    let cancelled = Arc::new(AtomicBool::new(false));
    let watcher = thread::spawn({
        let cancelled = cancelled.clone();
        move || -> Result<bool> {
            let deadline = Instant::now() + Duration::from_secs(2);
            let mut held = false;
            while Instant::now() < deadline && !held {
                held = client
                    .query_keymap()?
                    .reply()?
                    .keys
                    .iter()
                    .any(|byte| *byte != 0);
                thread::sleep(Duration::from_millis(1));
            }
            cancelled.store(true, Ordering::Release);
            Ok(held)
        }
    });

    let result = backend.perform(
        &target,
        capture.geometry,
        &Input::Keypress {
            key: "A".to_owned(),
            modifiers: vec![crate::Modifier::Ctrl],
            hold_ms: 3_000,
        },
        &cancelled,
    );
    assert!(watcher.join().unwrap()?);
    assert!(
        result
            .unwrap_err()
            .downcast_ref::<BackendInputFailure>()
            .is_some_and(|error| error.error.code == ErrorCode::Cancelled)
    );
    assert_eq!(backend.connection.query_keymap()?.reply()?.keys, [0; 32]);
    Ok(())
}
