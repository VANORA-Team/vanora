use std::{env, ffi::OsString, process::Stdio, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    process::{ChildStdout, Command},
    time::{sleep, timeout},
};
use vanora_protocol::computer_use::{
    Access, Action, Capabilities, ErrorCode, Failure, Frame, PROTOCOL_VERSION, Reply, Request,
    Scope, SessionState, TargetKind,
};

use super::{Transport, installed_fixture, picker_open, pixels, result, stop};
use crate::runtime::CancellationToken;

#[tokio::test]
#[ignore = "requires an installed Vanora and a macOS test desktop with Screen Recording off and a picker operator"]
async fn installed_macos_picker_observes_and_revokes_one_source() -> Result<()> {
    ensure!(
        cfg!(target_os = "macos"),
        "requires a macOS graphical login"
    );
    let (binary, mut args, title) = installed_fixture()?;
    let native_helper = binary
        .canonicalize()
        .context("resolve the installed Vanora executable")?
        .with_file_name("vanora-computer-use");
    let mut probe = Command::new(native_helper)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    probe
        .stdin
        .take()
        .context("missing native helper stdin")?
        .write_all(b"{\"op\":\"probe\"}\n")
        .await?;
    let output = timeout(Duration::from_secs(10), probe.wait_with_output()).await??;
    ensure!(
        output.status.success(),
        "installed native helper probe failed"
    );
    let permissions: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(permissions["result"]["sessionActive"], true);
    assert_eq!(permissions["result"]["nativePicker"], true);
    ensure!(
        permissions["result"]["screen"] == false,
        "turn off Screen Recording for Vanora before running this test"
    );

    let fixture_binary = env::var_os("VANORA_MACOS_DESKTOP_FIXTURE")
        .context("run the macOS smoke script with --verify-native-picker")?;
    let mut fixture = Command::new(fixture_binary)
        .arg(&title)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut events = BufReader::new(
        fixture
            .stdout
            .take()
            .context("missing picker fixture stdout")?,
    )
    .lines();
    wait_for_fixture_event(&mut events, "ready").await?;

    args.push(OsString::from("helper"));
    let token = CancellationToken::new();
    let mut helper = Transport::start(&binary, &args, &token).await?;
    assert_eq!(helper.protocol_version, PROTOCOL_VERSION);
    assert_eq!(
        helper
            .native_selection_available(Access::Observe, &token)
            .await?,
        Some(true)
    );
    assert_eq!(
        helper
            .native_selection_available(Access::Control, &token)
            .await?,
        Some(false)
    );

    eprintln!("Dismiss the macOS sharing picker without selecting a source.");
    let error = result(
        picker_open(
            &mut helper,
            "macos-picker-cancelled",
            Access::Observe,
            &token,
        )
        .await?,
    )
    .expect_err("dismissing the picker opened a grant");
    assert_eq!(error.downcast::<Failure>()?.code, ErrorCode::Cancelled);

    let id = "macos-picker-menu-stop";
    let frame = share_fixture(&mut helper, id, &title, &token).await?;
    let input = Request::Act {
        desktop_session_id: id.into(),
        frame_id: frame.frame_id,
        actions: vec![Action::Move { x: 1, y: 1 }],
        observe_after: false,
    };
    let Reply::Act { result: input } = result(helper.execute(input, &token).await?)? else {
        bail!("expected a macOS picker input rejection");
    };
    assert_eq!(input.completed_actions, 0);
    assert_eq!(
        input.error.map(|error| error.code),
        Some(ErrorCode::PermissionDenied)
    );

    eprintln!("Use the macOS menu bar sharing control to stop sharing the window.");
    timeout(
        Duration::from_secs(90),
        verify_revoked(&mut helper, id, &token),
    )
    .await
    .context("the menu bar sharing control did not revoke the grant")??;

    let id = "macos-picker-window-closed";
    share_fixture(&mut helper, id, &title, &token).await?;
    fixture
        .stdin
        .as_mut()
        .context("missing picker fixture stdin")?
        .write_all(b"close\n")
        .await?;
    wait_for_fixture_event(&mut events, "closed").await?;
    timeout(
        Duration::from_secs(10),
        verify_revoked(&mut helper, id, &token),
    )
    .await
    .context("closing the selected window did not revoke the grant")??;
    ensure!(
        fixture.try_wait()?.is_none(),
        "the selected window's owner exited"
    );
    fixture.kill().await?;
    stop(helper).await
}

async fn wait_for_fixture_event(
    events: &mut Lines<BufReader<ChildStdout>>,
    expected: &str,
) -> Result<()> {
    timeout(Duration::from_secs(10), async {
        while let Some(event) = events.next_line().await? {
            if event == expected {
                return Ok(());
            }
        }
        bail!("the picker fixture exited before reporting {expected}");
    })
    .await
    .context("timed out waiting for the macOS picker fixture")?
}

async fn share_fixture(
    helper: &mut Transport,
    id: &str,
    title: &str,
    token: &CancellationToken,
) -> Result<Frame> {
    eprintln!("Select the window '{title}' in the macOS sharing picker.");
    let Reply::Session {
        session,
        frame: Some(frame),
    } = result(picker_open(helper, id, Access::Observe, token).await?)?
    else {
        bail!("the macOS picker did not open the fixture and capture a frame");
    };
    let target = session.target.context("missing macOS picker target")?;
    assert_eq!(session.desktop_session_id, id);
    assert_eq!(session.state, SessionState::Active);
    assert_eq!(session.access, Access::Observe);
    assert_eq!(session.capabilities, Capabilities::default());
    assert_eq!(target.kind, TargetKind::Surface);
    assert_eq!(
        session.scope,
        Scope::Target {
            target_id: target.id.clone()
        }
    );
    let image = pixels(&frame)?;
    let red = image
        .pixels()
        .filter(|p| p[0] > 160 && p[1] < 80 && (45..120).contains(&p[2]))
        .count();
    let blue = image
        .pixels()
        .filter(|p| p[0] < 60 && p[1] < 95 && p[2] > 170)
        .count();
    ensure!(
        red as u64 > u64::from(image.width()) * u64::from(image.height()) / 2 && blue >= 10,
        "the frame did not contain the selected fixture window's red background and blue marker"
    );

    let Reply::Targets { targets } = result(
        helper
            .execute(
                Request::Targets {
                    desktop_session_id: id.into(),
                },
                token,
            )
            .await?,
    )?
    else {
        bail!("expected the one macOS picker target");
    };
    assert_eq!(targets, [target]);
    Ok(frame)
}

async fn verify_revoked(helper: &mut Transport, id: &str, token: &CancellationToken) -> Result<()> {
    loop {
        match result(
            helper
                .execute(
                    Request::Status {
                        desktop_session_id: id.into(),
                    },
                    token,
                )
                .await?,
        )? {
            Reply::Session {
                session,
                frame: None,
            } if session.state == SessionState::Closed => {
                ensure!(
                    session.target.is_none(),
                    "a revoked scope retained its picker target"
                );
                break;
            }
            Reply::Session { frame: None, .. } => sleep(Duration::from_millis(250)).await,
            _ => bail!("unexpected macOS picker status"),
        }
    }
    let observe = Request::Observe {
        desktop_session_id: id.into(),
        crop: None,
    };
    let error = result(helper.execute(observe, token).await?)
        .expect_err("a revoked macOS grant returned a frame");
    assert_eq!(error.downcast::<Failure>()?.code, ErrorCode::SessionClosed);
    Ok(())
}
