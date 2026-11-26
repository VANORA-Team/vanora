use std::{env, ffi::OsString, io::Cursor, path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader, Limits, RgbaImage};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};
use vanora_protocol::computer_use::{
    Access, Action, ActionOutcome, Button, CLIPBOARD_PROTOCOL_VERSION, Capabilities, Delivery,
    ErrorCode, Failure, Frame, Grant, HelperCommand, HelperReply, Observation, PROTOCOL_VERSION,
    Reply, Request, Scope, SessionState, Target, TargetKind, TypeMethod,
};

use super::Transport;
use crate::CancellationToken;

#[path = "macos_picker_smoke.rs"]
mod macos_picker_smoke;
#[path = "terminal_smoke.rs"]
mod terminal_smoke;
#[path = "windows_takeover_smoke.rs"]
mod windows_takeover_smoke;

const MAX_WIDTH: u32 = 320;
const MAX_HEIGHT: u32 = 240;

fn installed_binary() -> Result<PathBuf> {
    let binary = env::var_os("VANORA_DESKTOP_SMOKE_BINARY")
        .map(PathBuf::from)
        .context("set VANORA_DESKTOP_SMOKE_BINARY to the absolute installed executable path")?;
    ensure!(
        binary.is_absolute(),
        "the installed binary path must be absolute"
    );
    Ok(binary)
}

fn installed_fixture() -> Result<(PathBuf, Vec<OsString>, String)> {
    let binary = installed_binary()?;
    let title = env::var("VANORA_DESKTOP_SMOKE_WINDOW")
        .context("set VANORA_DESKTOP_SMOKE_WINDOW to the exact fixture window title")?;
    ensure!(
        !title.is_empty(),
        "the fixture window title must be nonempty"
    );
    if cfg!(target_os = "macos") {
        ensure!(
            env::var_os("VANORA_MACOS_DESKTOP_HELPER").is_none(),
            "unset VANORA_MACOS_DESKTOP_HELPER to check the installed bundle"
        );
    }

    let mut args = vec![OsString::from("computer-use")];
    if let Some(display) = env::var_os("VANORA_DESKTOP_SMOKE_X11_DISPLAY") {
        args.extend([OsString::from("--display"), display]);
    }
    Ok((binary, args, title))
}

async fn find_target(
    helper: &mut Transport,
    title: &str,
    token: &CancellationToken,
) -> Result<Target> {
    let targets = match helper
        .request(HelperCommand::AvailableTargets, token)
        .await?
    {
        HelperReply::Targets { targets } => targets,
        HelperReply::Error { error } => return Err(error.into()),
        _ => bail!("expected desktop target candidates"),
    };
    let mut matches = targets
        .into_iter()
        .filter(|target| target.kind == TargetKind::Window && target.title == title);
    let target = matches
        .next()
        .context("the fixture window was not listed")?;
    ensure!(
        matches.next().is_none(),
        "the fixture window title is ambiguous"
    );
    Ok(target)
}

fn pixels(frame: &Frame) -> Result<RgbaImage> {
    decode_pixels(frame, MAX_WIDTH, MAX_HEIGHT)
}

fn decode_pixels(frame: &Frame, max_width: u32, max_height: u32) -> Result<RgbaImage> {
    assert_eq!(frame.mime_type, "image/png");
    let bytes = STANDARD
        .decode(&frame.data)
        .context("decode native PNG body")?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(max_width);
    limits.max_image_height = Some(max_height);
    reader.limits(limits);
    let pixels = reader
        .decode()
        .context("decode native PNG pixels")?
        .into_rgba8();
    assert_eq!(pixels.dimensions(), (frame.width, frame.height));
    Ok(pixels)
}

#[tokio::test]
#[ignore = "requires an installed Vanora and an explicitly named window on a dedicated test desktop"]
async fn installed_desktop_helper_observes_the_selected_window() -> Result<()> {
    let (binary, mut args, title) = installed_fixture()?;
    let status = timeout(
        Duration::from_secs(20),
        Command::new(&binary)
            .args(&args)
            .arg("status")
            .kill_on_drop(true)
            .output(),
    )
    .await
    .context("wait for installed desktop diagnostics")??;
    ensure!(
        status.status.success(),
        "installed desktop diagnostics failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let _: Capabilities =
        serde_json::from_slice(&status.stdout).context("decode installed desktop capabilities")?;

    args.push(OsString::from("helper"));
    let token = CancellationToken::new();
    let mut helper = Transport::start(&binary, &args, &token).await?;
    assert_eq!(helper.protocol_version, PROTOCOL_VERSION);
    let target = find_target(&mut helper, &title, &token).await?;

    let mut contender = Transport::start(&binary, &args, &token).await?;
    let busy = contender
        .request(HelperCommand::AvailableTargets, &token)
        .await?;
    ensure!(
        matches!(busy, HelperReply::Error { error } if error.code == ErrorCode::DesktopBusy),
        "a second helper did not report the desktop as busy"
    );

    let session_id = "installed-desktop-smoke".to_owned();
    let scope = Scope::Target {
        target_id: target.id.clone(),
    };
    let grant = Grant {
        desktop_session_id: session_id.clone(),
        scope: scope.clone(),
        access: Access::Observe,
        clipboard_write: false,
        max_image_width: MAX_WIDTH,
        max_image_height: MAX_HEIGHT,
    };
    let opened = result(
        helper
            .request(HelperCommand::Open { grant }, &token)
            .await?,
    )?;
    let Reply::Session {
        session,
        frame: Some(frame),
    } = opened
    else {
        bail!("the installed helper did not open the fixture and capture its first frame");
    };
    assert_eq!(session.state, SessionState::Active);
    assert_eq!(session.access, Access::Observe);
    assert_eq!(session.scope, scope);
    ensure!(
        session.target.as_ref() == Some(&target),
        "the installed helper opened the wrong window"
    );
    assert_eq!(session.capabilities, Capabilities::default());
    let listed = helper
        .execute(
            Request::Targets {
                desktop_session_id: session_id.clone(),
            },
            &token,
        )
        .await?;
    let Reply::Targets { targets } = result(listed)? else {
        bail!("expected the list of authorized targets");
    };
    ensure!(
        targets == [target],
        "the observation grant exposed another target"
    );

    let pixels = pixels(&frame)?;
    let mut colors = pixels
        .pixels()
        .filter(|pixel| pixel[3] > 128)
        .map(|pixel| &pixel.0[..3]);
    let first_color = colors
        .next()
        .context("captured fixture has no visible pixels")?;
    ensure!(
        colors.any(|color| color != first_color),
        "captured fixture has no visible contrast"
    );

    let action = Request::Act {
        desktop_session_id: session_id.clone(),
        frame_id: frame.frame_id,
        actions: vec![Action::Wait { duration_ms: 1 }],
        observe_after: false,
    };
    let Reply::Act { result: denied } = result(helper.execute(action, &token).await?)? else {
        bail!("expected the action batch to be rejected by the observation grant");
    };
    assert_eq!(denied.outcome, ActionOutcome::Failed);
    assert_eq!(denied.completed_actions, 0);
    assert_eq!(denied.delivery, Delivery::NotSent);
    assert_eq!(denied.observation, Observation::Skipped);
    assert!(denied.frame.is_none());
    assert_eq!(
        denied.error.map(|error| error.code),
        Some(ErrorCode::PermissionDenied)
    );

    let closed = helper
        .execute(
            Request::Close {
                desktop_session_id: session_id.clone(),
            },
            &token,
        )
        .await?;
    let Reply::Session {
        session,
        frame: None,
    } = result(closed)?
    else {
        bail!("closing the grant should return a session without a frame");
    };
    assert_eq!(session.state, SessionState::Closed);
    let observed = helper
        .execute(
            Request::Observe {
                desktop_session_id: session_id,
                crop: None,
            },
            &token,
        )
        .await?;
    ensure!(
        matches!(observed, HelperReply::Result { result: Reply::Error { error } } if error.code == ErrorCode::SessionClosed),
        "a closed grant did not reject observation"
    );
    stop(helper).await?;

    let available = contender
        .request(HelperCommand::AvailableTargets, &token)
        .await?;
    ensure!(
        matches!(available, HelperReply::Targets { .. }),
        "the helper did not release the desktop"
    );
    stop(contender).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires installed Vanora, a focused native editor fixture, and permission to overwrite the test desktop clipboard"]
async fn installed_clipboard_paste_reaches_the_native_editor() -> Result<()> {
    let (binary, mut args, title) = installed_fixture()?;
    let events = env::var_os("VANORA_DESKTOP_SMOKE_PASTE_EVENTS")
        .map(PathBuf::from)
        .context("set VANORA_DESKTOP_SMOKE_PASTE_EVENTS to the fixture event log")?;
    ensure!(
        events.is_absolute(),
        "the fixture event log path must be absolute"
    );
    let saw_paste = || -> Result<bool> {
        let log = std::fs::read_to_string(&events).context("read the native editor event log")?;
        Ok(log.lines().any(|event| event == "paste-text"))
    };
    ensure!(!saw_paste()?, "the native fixture already reported a paste");

    args.push(OsString::from("helper"));
    let token = CancellationToken::new();
    let mut helper = Transport::start(&binary, &args, &token).await?;
    ensure!(
        helper.protocol_version >= CLIPBOARD_PROTOCOL_VERSION,
        "the installed helper cannot grant clipboard writes"
    );
    let target = find_target(&mut helper, &title, &token).await?;
    let session_id = "installed-clipboard-smoke";
    const SIDE: u32 = 512;
    let grant = Grant {
        desktop_session_id: session_id.to_owned(),
        scope: Scope::TestDesktop,
        access: Access::Control,
        clipboard_write: true,
        max_image_width: SIDE,
        max_image_height: SIDE,
    };
    let Reply::Session { session, .. } = result(
        helper
            .request(HelperCommand::Open { grant }, &token)
            .await?,
    )?
    else {
        bail!("the installed helper did not open the clipboard control grant");
    };
    assert_eq!(session.state, SessionState::Active);
    assert_eq!(session.access, Access::Control);
    assert!(session.capabilities.clipboard_write);

    let Reply::Session {
        session,
        frame: Some(before),
    } = result(
        helper
            .execute(
                Request::Select {
                    desktop_session_id: session_id.to_owned(),
                    target_id: target.id.clone(),
                },
                &token,
            )
            .await?,
    )?
    else {
        bail!("the installed helper did not capture the native editor");
    };
    assert_eq!(session.target, Some(target));
    let before_pixels = decode_pixels(&before, SIDE, SIDE)?;
    let Reply::Act { result: paste } = result(
        helper
            .execute(
                Request::Act {
                    desktop_session_id: session_id.to_owned(),
                    frame_id: before.frame_id.clone(),
                    actions: vec![Action::Type {
                        text: "Vanora 粘贴 👩‍🚀".to_owned(),
                        method: TypeMethod::Paste,
                    }],
                    observe_after: false,
                },
                &token,
            )
            .await?,
    )?
    else {
        bail!("the installed helper did not report the paste result");
    };
    assert_eq!(paste.outcome, ActionOutcome::Completed, "{:?}", paste.error);
    assert_eq!(paste.delivery, Delivery::Sent);

    timeout(Duration::from_secs(5), async {
        while !saw_paste()? {
            sleep(Duration::from_millis(40)).await;
        }
        Ok::<(), anyhow::Error>(())
    })
    .await
    .context("the native editor did not report the exact pasted text")??;
    timeout(Duration::from_secs(5), async {
        loop {
            let Reply::Observation { frame } = result(
                helper
                    .execute(
                        Request::Observe {
                            desktop_session_id: session_id.to_owned(),
                            crop: None,
                        },
                        &token,
                    )
                    .await?,
            )?
            else {
                bail!("the installed helper did not capture the editor after pasting");
            };
            assert_ne!(frame.frame_id, before.frame_id);
            let after = decode_pixels(&frame, SIDE, SIDE)?;
            assert_eq!(after.dimensions(), before_pixels.dimensions());
            // A single-pixel caret blink cannot satisfy this row-level repaint check.
            if before_pixels
                .rows()
                .zip(after.rows())
                .any(|(before, after)| {
                    before
                        .zip(after)
                        .filter(|(before, after)| before != after)
                        .take(8)
                        .count()
                        == 8
                })
            {
                return Ok::<(), anyhow::Error>(());
            }
            sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .context("the native editor did not repaint after pasting")??;

    let Reply::Session { session, .. } = result(
        helper
            .execute(
                Request::Close {
                    desktop_session_id: session_id.to_owned(),
                },
                &token,
            )
            .await?,
    )?
    else {
        bail!("the installed helper did not close the clipboard grant");
    };
    assert_eq!(session.state, SessionState::Closed);
    stop(helper).await
}

#[tokio::test]
#[ignore = "requires an installed Vanora and a focused, stateful button fixture on a dedicated test desktop"]
async fn installed_desktop_helper_invokes_the_selected_control() -> Result<()> {
    let (binary, mut args, title) = installed_fixture()?;
    let label = env::var("VANORA_DESKTOP_SMOKE_INITIAL_LABEL")
        .context("set VANORA_DESKTOP_SMOKE_INITIAL_LABEL to the fixture button's name")?;
    let activated = env::var("VANORA_DESKTOP_SMOKE_ACTIVATED_LABEL")
        .context("set VANORA_DESKTOP_SMOKE_ACTIVATED_LABEL to the button's name after one press")?;
    ensure!(
        !label.is_empty() && !activated.is_empty() && label != activated,
        "the initial and activated labels must be nonempty and distinct"
    );
    args.push(OsString::from("helper"));
    let token = CancellationToken::new();
    let mut helper = Transport::start(&binary, &args, &token).await?;
    assert_eq!(helper.protocol_version, PROTOCOL_VERSION);
    let target = find_target(&mut helper, &title, &token).await?;
    let session_id = "installed-desktop-invoke-smoke".to_owned();
    let grant = Grant {
        desktop_session_id: session_id.clone(),
        scope: Scope::TestDesktop,
        access: Access::Control,
        clipboard_write: false,
        max_image_width: MAX_WIDTH,
        max_image_height: MAX_HEIGHT,
    };
    let Reply::Session { session, .. } = result(
        helper
            .request(HelperCommand::Open { grant }, &token)
            .await?,
    )?
    else {
        bail!("expected a control grant on the dedicated test desktop");
    };
    assert_eq!(session.state, SessionState::Active);
    assert_eq!(session.access, Access::Control);

    let selected = helper
        .execute(
            Request::Select {
                desktop_session_id: session_id.clone(),
                target_id: target.id.clone(),
            },
            &token,
        )
        .await?;
    let Reply::Session {
        session,
        frame: Some(frame),
    } = result(selected)?
    else {
        bail!("selecting the fixture did not capture a frame");
    };
    assert_eq!(session.target, Some(target));
    let before = pixels(&frame)?;

    let accessibility = Request::Accessibility {
        desktop_session_id: session_id.clone(),
    };
    let Reply::AccessibilityInteractive {
        snapshot_id,
        tree,
        invokable,
    } = result(helper.execute(accessibility.clone(), &token).await?)?
    else {
        bail!("the installed helper did not advertise an interactive accessibility snapshot");
    };
    let mut controls = invokable.into_iter().filter(|control| {
        tree.nodes
            .get(control.node_index)
            .and_then(|node| node.label.as_deref())
            == Some(label.as_str())
    });
    let control = controls
        .next()
        .context("the named fixture control is not invokable")?;
    ensure!(
        controls.next().is_none(),
        "the named fixture control is ambiguous"
    );
    let invoke = |operation_id| HelperCommand::Execute {
        request: Request::Invoke {
            desktop_session_id: session_id.clone(),
            snapshot_id: snapshot_id.clone(),
            element_id: control.element_id.clone(),
            observe_after: true,
        },
        operation_id: Some(operation_id),
    };
    let first = result(helper.request(invoke(1), &token).await?)?;
    let Reply::Act { result: pressed } = &first else {
        bail!("expected an invocation result");
    };
    assert_eq!(pressed.outcome, ActionOutcome::Completed);
    assert_eq!(pressed.delivery, Delivery::Sent);
    assert_eq!(pressed.completed_actions, 1);
    assert_eq!(pressed.observation, Observation::Fresh);
    ensure!(pressed.error.is_none(), "the invocation reported an error");
    pixels(
        pressed
            .frame
            .as_ref()
            .context("invocation did not return its new frame")?,
    )?;

    let replay = result(helper.request(invoke(1), &token).await?)?;
    ensure!(
        replay == first,
        "replaying the same operation ID did not return the recorded invocation"
    );
    let Reply::Act { result: stale } = result(helper.request(invoke(2), &token).await?)? else {
        bail!("expected a rejection for the consumed element reference");
    };
    assert_eq!(stale.delivery, Delivery::NotSent);
    assert_eq!(stale.completed_actions, 0);
    assert_eq!(
        stale.error.map(|error| error.code),
        Some(ErrorCode::SnapshotStale)
    );

    let observe = Request::Observe {
        desktop_session_id: session_id,
        crop: None,
    };
    timeout(Duration::from_secs(10), async {
        loop {
            let snapshot = result(helper.execute(accessibility.clone(), &token).await?)?;
            if let Reply::Accessibility { tree, .. } | Reply::AccessibilityInteractive { tree, .. } = snapshot
                && tree.nodes.iter().any(|node| node.label.as_deref() == Some(activated.as_str()))
            {
                let Reply::Observation { frame } = result(helper.execute(observe.clone(), &token).await?)? else {
                    bail!("expected a screenshot of the activated fixture window");
                };
                if pixels(&frame)? != before { return Ok::<(), anyhow::Error>(()); }
            }
            sleep(Duration::from_millis(100)).await;
        }
    }).await.context("the fixture did not show one invocation in its accessible label and PNG pixels")??;
    stop(helper).await
}

#[tokio::test]
#[ignore = "requires installed Vanora and an unlocked Windows test desktop with an operator at the system picker"]
async fn installed_windows_native_picker_scopes_the_selected_window() -> Result<()> {
    let binary = installed_binary()?;
    let title = env::var("VANORA_DESKTOP_SMOKE_WINDOW")
        .context("run Windows smoke.ps1 with -NativePicker to create the fixture")?;
    let args = ["computer-use", "helper"].map(OsString::from);
    let token = CancellationToken::new();
    let mut helper = Transport::start(&binary, &args, &token).await?;
    assert_eq!(helper.protocol_version, PROTOCOL_VERSION);

    for (id, access, expected, instruction) in [
        (
            "windows-native-picker-cancelled",
            Access::Observe,
            ErrorCode::Cancelled,
            "Dismiss the Windows sharing picker without selecting a source.".to_owned(),
        ),
        (
            "windows-native-picker-window-control",
            Access::Control,
            ErrorCode::CapabilityUnavailable,
            format!("Select the window '{title}' to verify that this source cannot grant control."),
        ),
    ] {
        eprintln!("{instruction}");
        let error = result(picker_open(&mut helper, id, access, &token).await?)
            .expect_err("an unsuccessful picker selection must not open a session");
        assert_eq!(error.downcast::<Failure>()?.code, expected);
        let status = helper
            .execute(
                Request::Status {
                    desktop_session_id: id.into(),
                },
                &token,
            )
            .await?;
        let error = result(status).expect_err("a rejected selection left an active grant");
        assert_eq!(error.downcast::<Failure>()?.code, ErrorCode::SessionClosed);
    }

    let id = "windows-native-picker-window";
    eprintln!("Select the window '{title}' to authorize observation.");
    let Reply::Session {
        session,
        frame: Some(frame),
    } = result(picker_open(&mut helper, id, Access::Observe, &token).await?)?
    else {
        bail!("the Windows picker did not open the selected window and capture a frame");
    };
    let target = session.target.context("missing picker target")?;
    assert_eq!(session.desktop_session_id, id);
    assert_eq!(session.state, SessionState::Active);
    assert_eq!(session.access, Access::Observe);
    assert_eq!(
        session.scope,
        Scope::Target {
            target_id: target.id.clone(),
        }
    );
    assert!(matches!(
        target.kind,
        TargetKind::Window | TargetKind::Surface
    ));
    assert_eq!(session.capabilities, Capabilities::default());
    let image = pixels(&frame)?;
    let fixture_pixels = image
        .pixels()
        .filter(|pixel| picker_fixture_pixel(pixel))
        .count();
    ensure!(
        fixture_pixels as u64 > u64::from(image.width()) * u64::from(image.height()) / 2,
        "the selected frame did not contain the Windows fixture background",
    );
    verify_windows_picker_target(&mut helper, id, target, &token).await?;

    let click = Request::Act {
        desktop_session_id: id.into(),
        frame_id: frame.frame_id,
        actions: vec![Action::Click {
            x: frame.width / 2,
            y: frame.height / 2,
            button: Button::Left,
            count: 1,
        }],
        observe_after: false,
    };
    let Reply::Act { result: action } = result(helper.execute(click, &token).await?)? else {
        bail!("expected a Windows picker input rejection");
    };
    assert_eq!(action.outcome, ActionOutcome::Failed);
    assert_eq!(action.delivery, Delivery::NotSent);
    assert_eq!(action.completed_actions, 0);
    assert_eq!(
        action.error.map(|error| error.code),
        Some(ErrorCode::PermissionDenied)
    );
    close_windows_picker(helper, id, &token).await
}

#[tokio::test]
#[ignore = "requires installed Vanora, Windows with typed WGC picker targets, and a dedicated display test operator"]
async fn installed_windows_native_picker_scopes_display_control() -> Result<()> {
    let binary = installed_binary()?;
    let title = env::var("VANORA_DESKTOP_SMOKE_WINDOW")
        .context("run Windows smoke.ps1 with -NativePickerDisplayControl to create the fixture")?;
    let events = env::var_os("VANORA_DESKTOP_SMOKE_POINTER_EVENTS")
        .context("the Windows fixture must record pointer events")?;
    let args = ["computer-use", "helper"].map(OsString::from);
    let token = CancellationToken::new();
    let mut helper = Transport::start(&binary, &args, &token).await?;
    let id = "windows-native-picker-display";
    eprintln!(
        "Select the dedicated test display containing '{title}' for control, then keep the pointer still."
    );
    let Reply::Session {
        session,
        frame: Some(frame),
    } = result(picker_open(&mut helper, id, Access::Control, &token).await?)?
    else {
        bail!("the Windows picker did not authorize the selected display");
    };
    let target = session.target.context("missing picker display")?;
    assert_eq!(session.desktop_session_id, id);
    assert_eq!(session.state, SessionState::Active);
    assert_eq!(session.access, Access::Control);
    assert_eq!(target.kind, TargetKind::Display);
    assert_eq!(
        session.scope,
        Scope::Display {
            target_id: target.id.clone(),
        }
    );
    assert!(session.capabilities.pointer);
    verify_windows_picker_target(&mut helper, id, target, &token).await?;

    let image = pixels(&frame)?;
    let (x, y) = image
        .enumerate_pixels()
        .find(|&(x, y, pixel)| {
            picker_fixture_pixel(pixel)
                && x >= 2
                && y >= 2
                && x + 2 < image.width()
                && y + 2 < image.height()
                && [(x - 2, y), (x + 2, y), (x, y - 2), (x, y + 2)]
                    .into_iter()
                    .all(|(x, y)| picker_fixture_pixel(image.get_pixel(x, y)))
        })
        .map(|(x, y, _)| (x, y))
        .context("the selected display did not include the visible Windows fixture")?;
    let event_offset = std::fs::read_to_string(&events)?.len();
    let move_pointer = Request::Act {
        desktop_session_id: id.into(),
        frame_id: frame.frame_id,
        actions: vec![Action::Move { x, y }],
        observe_after: false,
    };
    let Reply::Act { result: action } = result(helper.execute(move_pointer, &token).await?)? else {
        bail!("expected delivery confirmation for the display pointer move");
    };
    assert_eq!(action.outcome, ActionOutcome::Completed, "{action:?}");
    assert_eq!(action.delivery, Delivery::Sent);
    assert_eq!(action.completed_actions, 1);
    let matches_axis = |origin: i32, span: i32, picked: u32, frame_span: u32, actual: i32| {
        let scale = f64::from(span) / f64::from(frame_span);
        let expected = f64::from(origin) + (f64::from(picked) + 0.5) * scale;
        scale > 0.0 && (expected - f64::from(actual)).abs() <= scale + 1.0
    };
    timeout(Duration::from_secs(5), async {
        loop {
            let recorded = std::fs::read_to_string(&events)?;
            let moved = recorded
                .get(event_offset..)
                .into_iter()
                .flat_map(str::lines)
                .filter_map(|line| serde_json::from_str::<[i32; 6]>(line).ok())
                .any(|[left, top, width, height, actual_x, actual_y]| {
                    matches_axis(left, width, x, frame.width, actual_x)
                        && matches_axis(top, height, y, frame.height, actual_y)
                });
            if moved {
                return Ok::<_, anyhow::Error>(());
            }
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .context("the Windows fixture did not receive a move matching the selected display pixel")??;
    close_windows_picker(helper, id, &token).await
}

async fn picker_open(
    helper: &mut Transport,
    desktop_session_id: &str,
    access: Access,
    token: &CancellationToken,
) -> Result<HelperReply> {
    helper
        .request(
            HelperCommand::OpenNative {
                desktop_session_id: desktop_session_id.into(),
                access,
                clipboard_write: false,
                max_image_width: MAX_WIDTH,
                max_image_height: MAX_HEIGHT,
            },
            token,
        )
        .await
}

fn picker_fixture_pixel(pixel: &image::Rgba<u8>) -> bool {
    pixel[3] > 128
        && pixel.0[..3]
            .iter()
            .zip([0x24, 0x90, 0xa8])
            .all(|(actual, expected)| actual.abs_diff(expected) <= 5)
}

async fn verify_windows_picker_target(
    helper: &mut Transport,
    desktop_session_id: &str,
    target: Target,
    token: &CancellationToken,
) -> Result<()> {
    let listed = helper
        .execute(
            Request::Targets {
                desktop_session_id: desktop_session_id.into(),
            },
            token,
        )
        .await?;
    let Reply::Targets { targets } = result(listed)? else {
        bail!("expected the Windows picker to list its one authorized target");
    };
    assert_eq!(targets, [target]);
    let denied = helper
        .execute(
            Request::Select {
                desktop_session_id: desktop_session_id.into(),
                target_id: "unselected-windows-picker-target".into(),
            },
            token,
        )
        .await?;
    let error = result(denied).expect_err("a Windows picker grant selected another source");
    assert_eq!(error.downcast::<Failure>()?.code, ErrorCode::TargetChanged);
    Ok(())
}

async fn close_windows_picker(
    mut helper: Transport,
    desktop_session_id: &str,
    token: &CancellationToken,
) -> Result<()> {
    let closed = result(
        helper
            .execute(
                Request::Close {
                    desktop_session_id: desktop_session_id.into(),
                },
                token,
            )
            .await?,
    )?;
    ensure!(
        matches!(closed, Reply::Session { session, frame: None } if session.state == SessionState::Closed),
        "the Windows picker grant did not close",
    );
    stop(helper).await
}

#[cfg(target_os = "linux")]
#[tokio::test]
#[ignore = "requires installed Vanora, GTK4/PyGObject, and interactive portal consent on a dedicated Wayland desktop"]
async fn installed_wayland_helper_drags_as_its_first_input() -> Result<()> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use vanora_protocol::computer_use::Point;

    let binary = installed_binary()?;
    ensure!(
        env::var_os("WAYLAND_DISPLAY").is_some(),
        "run on a dedicated Wayland desktop"
    );
    let mut fixture = Command::new("python3")
        .args(["-c", include_str!("fixtures/wayland_drag.py")])
        .env("GDK_BACKEND", "wayland")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("launch GTK4 drag fixture")?;
    let mut events = BufReader::new(fixture.stdout.take().context("GTK fixture stdout")?).lines();
    let ready = timeout(Duration::from_secs(15), events.next_line())
        .await
        .context("wait for the GTK fixture to map")??;
    ensure!(ready.as_deref() == Some("ready"), "GTK fixture did not map");

    let token = CancellationToken::new();
    let args = ["computer-use", "helper"].map(OsString::from);
    let mut helper = Transport::start(&binary, &args, &token).await?;
    let session_id = "installed-wayland-drag-smoke".to_owned();
    let grant = Grant {
        desktop_session_id: session_id.clone(),
        scope: Scope::Display {
            target_id: "wayland-portal-display".to_owned(),
        },
        access: Access::Control,
        clipboard_write: false,
        max_image_width: MAX_WIDTH,
        max_image_height: MAX_HEIGHT,
    };
    eprintln!(
        "Select the display with the green GTK fixture and allow remote interaction in the Wayland portal."
    );
    let opened = result(
        helper
            .request(HelperCommand::Open { grant }, &token)
            .await?,
    )?;
    let Reply::Session {
        session,
        frame: Some(mut frame),
    } = opened
    else {
        bail!("the Wayland helper did not capture the selected display");
    };
    ensure!(
        session.capabilities.pointer,
        "the Wayland portal did not grant pointer control"
    );

    let observe = Request::Observe {
        desktop_session_id: session_id.clone(),
        crop: None,
    };
    let frame = timeout(Duration::from_secs(10), async {
        loop {
            let image = pixels(&frame)?;
            let (x, y) = (image.width() / 8, image.height() / 8);
            let markers = [image.get_pixel(x, y), image.get_pixel(7 * x, 7 * y)];
            if markers.iter().all(|pixel| {
                pixel
                    .0
                    .iter()
                    .zip([0x32, 0xa8, 0x76, 0xff])
                    .all(|(actual, expected)| actual.abs_diff(expected) <= 4)
            }) {
                return Ok::<_, anyhow::Error>(frame);
            }
            sleep(Duration::from_millis(100)).await;
            let Reply::Observation { frame: observed } =
                result(helper.execute(observe.clone(), &token).await?)?
            else {
                bail!("expected a screenshot of the Wayland fixture");
            };
            frame = observed;
        }
    })
    .await
    .context("the captured display did not show the GTK fixture")??;

    let point = |x, y| Point {
        x: frame.width * x / 100,
        y: frame.height * y / 100,
    };
    let first = point(20, 28);
    let last = point(65, 58);
    let drag = Request::Act {
        desktop_session_id: session_id.clone(),
        frame_id: frame.frame_id,
        actions: vec![Action::Drag {
            path: vec![first, point(30, 35), point(44, 44), last],
        }],
        observe_after: false,
    };
    // The first portal input must be the drag so it exercises virtual-pointer initialization.
    let Reply::Act { result: action } = result(helper.execute(drag, &token).await?)? else {
        bail!("expected a Wayland drag result");
    };
    assert_eq!(action.outcome, ActionOutcome::Completed, "{action:?}");
    assert_eq!(action.delivery, Delivery::Sent);
    let event = timeout(Duration::from_secs(5), events.next_line())
        .await
        .context("GTK did not receive the first drag")??
        .context("GTK fixture exited before reporting a drag")?;
    let [width, height, start_x, start_y, end_x, end_y]: [f64; 6] = serde_json::from_str(&event)?;
    let expected = [
        f64::from(first.x) * width / f64::from(frame.width),
        f64::from(first.y) * height / f64::from(frame.height),
        f64::from(last.x) * width / f64::from(frame.width),
        f64::from(last.y) * height / f64::from(frame.height),
    ];
    let actual = [start_x, start_y, end_x, end_y];
    ensure!(
        actual
            .into_iter()
            .zip(expected)
            .all(|(actual, expected)| (actual - expected).abs() <= 2.0),
        "GTK drag coordinates {actual:?} differ from {expected:?}"
    );
    let closed = result(
        helper
            .execute(
                Request::Close {
                    desktop_session_id: session_id,
                },
                &token,
            )
            .await?,
    )?;
    ensure!(
        matches!(closed, Reply::Session { session, frame: None } if session.state == SessionState::Closed)
    );
    stop(helper).await
}

fn result(reply: HelperReply) -> Result<Reply> {
    match reply {
        HelperReply::Result {
            result: Reply::Error { error },
        }
        | HelperReply::Error { error } => Err(error.into()),
        HelperReply::Result { result } => Ok(result),
        _ => bail!("the installed helper did not return a desktop operation result"),
    }
}

async fn stop(mut helper: Transport) -> Result<()> {
    let mut connection = helper
        .connection
        .take()
        .context("desktop helper connection closed")?;
    drop(connection.writer.take());
    let mut child = connection
        .child
        .take()
        .context("desktop helper process missing")?;
    let status = timeout(Duration::from_secs(10), child.wait())
        .await
        .context("desktop helper did not exit after its input closed")??;
    ensure!(status.success(), "desktop helper exited with {status}");
    Ok(())
}
