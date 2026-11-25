use std::{env, ffi::OsString, io::Cursor, path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader, Limits, RgbaImage};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};
use vanora_protocol::computer_use::{
    Access, Action, ActionOutcome, Capabilities, Delivery, ErrorCode, Frame, Grant, HelperCommand,
    HelperReply, Observation, PROTOCOL_VERSION, Reply, Request, Scope, SessionState, Target,
    TargetKind,
};

use super::Transport;
use crate::CancellationToken;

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
    assert_eq!(frame.mime_type, "image/png");
    let bytes = STANDARD
        .decode(&frame.data)
        .context("decode native PNG body")?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_WIDTH);
    limits.max_image_height = Some(MAX_HEIGHT);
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
    drop(connection.stdin.take());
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
