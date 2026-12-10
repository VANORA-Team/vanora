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
            .stderr(Stdio::null())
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
    let number = number
        .trim()
        .parse::<u16>()
        .context("Xvfb did not provide a private display number")?;
    Ok((fixture, format!(":{number}")))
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
#[ignore = "requires Xvfb, AT-SPI, dbus-run-session, and Python GTK 3 and D-Bus bindings"]
fn accessibility_runtime_reads_the_selected_window_without_passwords() -> Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    struct RuntimeDirectory(std::path::PathBuf);
    impl Drop for RuntimeDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    let (_display, display) = start_display()?;
    let runtime =
        RuntimeDirectory(std::env::temp_dir().join(format!("vanora-atspi-{}", Uuid::new_v4())));
    std::fs::DirBuilder::new().mode(0o700).create(&runtime.0)?;
    let mut app = Xvfb(
        Command::new("dbus-run-session")
            .args([
                "--",
                "python3",
                "-u",
                "-c",
                include_str!("atspi_fixture.py"),
            ])
            .env("DISPLAY", &display)
            .env("GDK_BACKEND", "x11")
            .env("GDK_SCALE", "1")
            .env("XDG_RUNTIME_DIR", &runtime.0)
            .env("XDG_CONFIG_HOME", runtime.0.join("config"))
            .env("XDG_CACHE_HOME", runtime.0.join("cache"))
            .env("XDG_DATA_HOME", runtime.0.join("data"))
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("WAYLAND_SOCKET")
            .env_remove("AT_SPI_BUS_ADDRESS")
            .env_remove("NO_AT_BRIDGE")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .context("start GTK fixture on the private accessibility bus")?,
    );
    let stdin = app.0.stdin.take();
    let stdout = app
        .0
        .stdout
        .take()
        .context("GTK fixture stdout is unavailable")?;
    let (send, receive) = std::sync::mpsc::sync_channel(1);
    thread::spawn(move || {
        let ready = BufReader::new(stdout).lines().find_map(|line| match line {
            Ok(line) => line
                .strip_prefix("vanora-atspi-ready ")
                .map(str::to_owned)
                .map(Ok),
            Err(error) => Some(Err(error)),
        });
        let _ = send.send(ready);
    });
    let ready = receive
        .recv_timeout(Duration::from_secs(10))?
        .context("GTK fixture did not report its AT-SPI socket and window")??;
    let (xid, address) = ready
        .split_once('\t')
        .context("invalid GTK fixture ready record")?;
    let address: zbus::Address = address.parse()?;
    let xid: Window = xid.parse()?;
    let mut backend = X11Backend::connect(Some(&display))?;
    let targets = backend.targets()?;
    let target = targets
        .iter()
        .find(|target| {
            backend
                .resolve(target)
                .is_ok_and(|(window, _)| window == xid)
        })
        .context("GTK fixture window is unavailable")?;
    let cancelled = AtomicBool::new(false);
    let tree = backend
        .accessibility_from_address(target, &cancelled, address.clone())
        .context("read the initial GTK fixture tree")?;
    let content = tree
        .nodes
        .iter()
        .flat_map(|node| [node.label.as_deref(), node.text.as_deref()])
        .flatten()
        .collect::<Vec<_>>();
    assert!(
        content.contains(&"selected AT-SPI control"),
        "selected window control was not read"
    );
    assert!(!content.contains(&"sibling AT-SPI control"));
    assert!(!content.contains(&"fixture-private-password-label"));
    assert!(!content.contains(&"fixture-password-must-not-appear"));

    let sibling = targets
        .iter()
        .find(|candidate| candidate.title == target.title && candidate.id != target.id)
        .context("sibling GTK fixture window is unavailable")?;
    let (sibling_xid, _) = backend.resolve(sibling)?;

    let snapshot = |backend: &mut X11Backend, focus| -> Result<usize> {
        backend
            .connection
            .set_input_focus(InputFocus::PARENT, focus, x11rb::CURRENT_TIME)?
            .check()?;
        let snapshot = backend
            .capture_accessibility(target, &cancelled, address.clone(), true)
            .context("read the focused interactive GTK fixture tree")?;
        let [index] = snapshot.invokable_nodes.as_slice() else {
            bail!("the selected GTK window should expose one default button action");
        };
        assert_eq!(
            snapshot.tree.nodes[*index].label.as_deref(),
            Some("selected AT-SPI control")
        );
        Ok(*index)
    };
    let node = snapshot(&mut backend, xid)?;
    backend
        .connection
        .set_input_focus(InputFocus::PARENT, sibling_xid, x11rb::CURRENT_TIME)?
        .check()?;
    let error = backend
        .invoke_accessibility(target, node, &cancelled)
        .unwrap_err();
    assert_eq!(error.error.code, ErrorCode::TargetUnsafe);
    assert_eq!(error.delivery, Delivery::NotSent);

    let node = snapshot(&mut backend, xid)?;
    let error = backend
        .invoke_accessibility(target, node, &AtomicBool::new(true))
        .unwrap_err();
    assert_eq!(error.error.code, ErrorCode::Cancelled);
    assert_eq!(error.delivery, Delivery::NotSent);

    let node = snapshot(&mut backend, xid)?;
    backend
        .invoke_accessibility(target, node, &cancelled)
        .context("invoke the selected GTK fixture button")?;
    let replay = backend
        .invoke_accessibility(target, node, &cancelled)
        .unwrap_err();
    assert_eq!(replay.error.code, ErrorCode::SnapshotStale);
    assert_eq!(replay.delivery, Delivery::NotSent);
    let after = backend
        .accessibility_from_address(target, &cancelled, address.clone())
        .context("read the GTK fixture after the accepted button action")?;
    assert!(
        after
            .nodes
            .iter()
            .any(|node| node.label.as_deref() == Some("clicked 1"))
    );

    let (geometry, _) = backend.geometry(xid, 0)?;
    backend
        .connection
        .configure_window(
            sibling_xid,
            &ConfigureWindowAux::new()
                .x(geometry.x)
                .y(geometry.y)
                .width(geometry.width)
                .height(geometry.height),
        )?
        .check()?;
    let ambiguous = backend
        .accessibility_from_address(target, &cancelled, address)
        .unwrap_err();
    assert_eq!(ambiguous.code, ErrorCode::TargetUnsafe);

    drop(stdin);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if let Some(status) = app.0.try_wait()? {
            ensure!(status.success(), "GTK fixture exited with {status}");
            break;
        }
        ensure!(
            Instant::now() < deadline,
            "GTK fixture did not exit after EOF"
        );
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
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
fn maps_scaled_and_cropped_frames_to_real_x11_pointer_input() -> Result<()> {
    use crate::protocol::computer_use::{
        Access, ActResult, Action, ActionOutcome, Crop, Frame, Grant, Observation, Reply, Request,
        Scope,
    };
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use xproto::{CreateGCAux, Rectangle};

    let (_fixture, display) = start_display()?;
    let (client, screen) = RustConnection::connect(Some(&display))?;
    let root = client.setup().roots[screen].root;
    let window = window(&client, root, b"Coordinate fixture", 0xe73112, 20)?;
    let marker = client.generate_id()?;
    client
        .create_gc(marker, window, &CreateGCAux::new().foreground(0x1231e7))?
        .check()?;
    let paint_marker = || -> Result<()> {
        client
            .poly_fill_rectangle(
                window,
                marker,
                &[Rectangle {
                    x: 29,
                    y: 22,
                    width: 16,
                    height: 14,
                }],
            )?
            .check()?;
        Ok(())
    };
    paint_marker()?;

    let mut backend = X11Backend::connect(Some(&display))?;
    let target = visible_target(&mut backend, "Coordinate fixture")?;
    let desktop_session_id = "coordinate-fixture".to_owned();
    let (mut desktop, _) = crate::desktop::DesktopSession::open(
        Box::new(backend),
        Grant {
            desktop_session_id: desktop_session_id.clone(),
            scope: Scope::TestDesktop,
            access: Access::Control,
            clipboard_write: false,
            max_image_width: 50,
            max_image_height: 50,
        },
    )?;
    let cancelled = AtomicBool::new(false);
    let Reply::Session {
        frame: Some(full), ..
    } = desktop.execute(
        Request::Select {
            desktop_session_id: desktop_session_id.clone(),
            target_id: target.id,
        },
        &cancelled,
    )
    else {
        bail!("expected a frame for the authorized fixture window");
    };
    let decode = |frame: &Frame| -> Result<RgbaImage> {
        assert_eq!(frame.mime_type, "image/png");
        let image = image::load_from_memory(&STANDARD.decode(&frame.data)?)?.to_rgba8();
        assert_eq!(image.dimensions(), (frame.width, frame.height));
        Ok(image)
    };
    assert_eq!((full.width, full.height), (50, 35));
    let full_image = decode(&full)?;
    assert_eq!(*full_image.get_pixel(5, 5), Rgba([0xe7, 0x31, 0x12, 255]));
    assert_eq!(*full_image.get_pixel(17, 14), Rgba([0x12, 0x31, 0xe7, 255]));

    let Reply::Observation { frame: crop } = desktop.execute(
        Request::Observe {
            desktop_session_id: desktop_session_id.clone(),
            crop: Some(Crop {
                frame_id: full.frame_id.clone(),
                x: 10,
                y: 8,
                width: 15,
                height: 12,
            }),
        },
        &cancelled,
    ) else {
        bail!("expected a crop of the fixture frame");
    };
    assert_eq!((crop.width, crop.height), (50, 40));
    assert_eq!(
        *decode(&crop)?.get_pixel(25, 20),
        Rgba([0x12, 0x31, 0xe7, 255])
    );

    let click =
        |desktop: &mut crate::desktop::DesktopSession, frame: &Frame, x, y| -> Result<ActResult> {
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
                    observe_after: true,
                },
                &cancelled,
            );
            let Reply::Act { result } = reply else {
                bail!("expected an input result, got {reply:?}");
            };
            Ok(result)
        };
    let presses = || -> Result<Vec<(i16, i16, i16, i16)>> {
        let mut presses = Vec::new();
        while let Some(event) = client.poll_for_event()? {
            if let Event::ButtonPress(press) = event
                && press.event == window
            {
                presses.push((press.event_x, press.event_y, press.root_x, press.root_y));
            }
        }
        Ok(presses)
    };
    let clicked = click(&mut desktop, &crop, 25, 20)?;
    assert_eq!(clicked.outcome, ActionOutcome::Completed);
    assert_eq!(clicked.delivery, Delivery::Sent);
    assert_eq!(presses()?, [(35, 28, 55, 58)]);
    let previous = clicked
        .frame
        .context("click did not refresh the X11 frame")?;

    client
        .configure_window(
            window,
            &ConfigureWindowAux::new().x(-15).y(42).width(120).height(80),
        )?
        .check()?;
    paint_marker()?;
    let stale = click(&mut desktop, &previous, 17, 14)?;
    assert_eq!(stale.outcome, ActionOutcome::Failed);
    assert_eq!(stale.delivery, Delivery::NotSent);
    assert_eq!(
        stale.error.context("expected a stale geometry error")?.code,
        ErrorCode::TargetChanged
    );
    assert!(presses()?.is_empty());
    assert_eq!(stale.observation, Observation::Fresh);
    let resized = stale
        .frame
        .context("resize did not refresh the X11 frame")?;
    assert_eq!((resized.width, resized.height), (50, 33));
    assert_eq!(
        *decode(&resized)?.get_pixel(14, 11),
        Rgba([0x12, 0x31, 0xe7, 255])
    );

    let clicked = click(&mut desktop, &resized, 14, 11)?;
    assert_eq!(clicked.outcome, ActionOutcome::Completed);
    assert_eq!(clicked.delivery, Delivery::Sent);
    // X11 reports both the window-relative pixel and its on-screen location.
    assert_eq!(presses()?, [(34, 27, 19, 69)]);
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
        move || -> Result<()> {
            // XTEST reports fake input to every client except the one that
            // injected it, so the fixture's first key press is a deterministic
            // signal that the helper holds a key before this test cancels it.
            // MappingNotify cannot be masked off and may arrive first.
            let mut event = client.wait_for_event()?;
            while matches!(event, Event::MappingNotify(_)) {
                event = client.wait_for_event()?;
            }
            ensure!(
                matches!(event, Event::KeyPress(_)),
                "expected the key press the helper holds, got {event:?}"
            );
            cancelled.store(true, Ordering::Release);
            Ok(())
        }
    });

    let result = backend.perform(
        &target,
        capture.geometry,
        &Input::Keypress {
            key: "A".to_owned(),
            modifiers: vec![crate::desktop::Modifier::Ctrl],
            hold_ms: 3_000,
        },
        &cancelled,
    );
    watcher.join().unwrap()?;
    assert!(
        result
            .unwrap_err()
            .downcast_ref::<BackendInputFailure>()
            .is_some_and(|error| error.error.code == ErrorCode::Cancelled)
    );
    assert_eq!(backend.connection.query_keymap()?.reply()?.keys, [0; 32]);
    Ok(())
}

#[test]
#[ignore = "requires Xvfb and Python GTK 3"]
fn clipboard_paste_replaces_the_selection_only_for_the_focused_gtk_target() -> Result<()> {
    let (_fixture, display) = start_display()?;
    let (client, screen) = RustConnection::connect(Some(&display))?;
    let root = client.setup().roots[screen].root;
    let other = window(&client, root, b"Other focus", 0x222222, 170)?;
    let clipboard = client.intern_atom(false, b"CLIPBOARD")?.reply()?.atom;
    client
        .set_selection_owner(other, clipboard, x11rb::CURRENT_TIME)?
        .check()?;
    let mut app = Xvfb(
        Command::new("python3")
            .args([
                "-u",
                "-c",
                r#"
import gi
gi.require_version("Gtk", "3.0")
gi.require_version("GdkX11", "3.0")
from gi.repository import GdkX11, Gtk

window = Gtk.Window(title="Vanora Clipboard Fixture")
entry = Gtk.Entry()
entry.connect("changed", lambda entry: print(entry.get_text(), flush=True))
window.add(entry)
window.show_all()
entry.grab_focus()
print(window.get_window().get_xid(), flush=True)
Gtk.main()
"#,
            ])
            .env("DISPLAY", &display)
            .env("GDK_BACKEND", "x11")
            .env("GDK_SCALE", "1")
            .env("NO_AT_BRIDGE", "1")
            .env_remove("WAYLAND_DISPLAY")
            .stdout(Stdio::piped())
            .spawn()
            .context("start the native GTK clipboard fixture")?,
    );
    let stdout = app
        .0
        .stdout
        .take()
        .context("GTK fixture stdout is unavailable")?;
    let (send, receive) = std::sync::mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout)
            .lines()
            .map_while(std::io::Result::ok)
        {
            if send.send(line).is_err() {
                break;
            }
        }
    });
    let xid: Window = receive.recv_timeout(Duration::from_secs(5))?.parse()?;
    let mut backend = X11Backend::connect(Some(&display))?;
    let target = visible_target(&mut backend, "Vanora Clipboard Fixture")?;
    let geometry = backend.capture(&target)?.geometry;
    let cancelled = AtomicBool::new(false);
    let text = "原生粘贴 café 🚀";
    client
        .set_input_focus(InputFocus::PARENT, other, x11rb::CURRENT_TIME)?
        .check()?;
    let failure = backend
        .paste(&target, geometry, text, &cancelled)
        .unwrap_err();
    assert_eq!(
        failure.downcast::<BackendInputFailure>()?.error.code,
        ErrorCode::TargetUnsafe
    );
    assert_eq!(client.get_selection_owner(clipboard)?.reply()?.owner, other);
    client
        .set_input_focus(InputFocus::PARENT, xid, x11rb::CURRENT_TIME)?
        .check()?;
    let shift = Keymap::read(&backend.connection)?.key("Shift", &[])?;
    let shift = shift.codes().next().context("no Shift key")?;
    xtest::fake_input(&client, xproto::KEY_PRESS_EVENT, shift, 0, root, 0, 0, 0)?.check()?;
    let failure = backend
        .paste(&target, geometry, text, &cancelled)
        .unwrap_err();
    xtest::fake_input(&client, xproto::KEY_RELEASE_EVENT, shift, 0, root, 0, 0, 0)?.check()?;
    assert_eq!(
        failure.downcast::<BackendInputFailure>()?.error.code,
        ErrorCode::TargetUnsafe
    );
    assert_eq!(client.get_selection_owner(clipboard)?.reply()?.owner, other);
    backend.paste(&target, geometry, text, &cancelled)?;
    assert_eq!(receive.recv_timeout(Duration::from_secs(5))?, text);
    assert_eq!(client.query_keymap()?.reply()?.keys, [0; 32]);

    // Closing our helper must preserve a subsequent clipboard copy by the user.
    client
        .set_selection_owner(other, clipboard, x11rb::CURRENT_TIME)?
        .check()?;
    backend.close()?;
    assert_eq!(client.get_selection_owner(clipboard)?.reply()?.owner, other);
    Ok(())
}
