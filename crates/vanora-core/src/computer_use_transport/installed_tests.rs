use std::{env, ffi::OsString, io::Cursor, path::PathBuf, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use image::{ImageFormat, ImageReader, Limits};
use tokio::{process::Command, time::timeout};
use vanora_protocol::computer_use::{
    Access, Action, ActionOutcome, Capabilities, Delivery, ErrorCode, Grant, HelperCommand,
    HelperReply, Observation, PROTOCOL_VERSION, Reply, Request, Scope, SessionState, TargetKind,
};

use super::Transport;
use crate::CancellationToken;

#[tokio::test]
#[ignore = "requires an installed Vanora and an explicitly named window on a dedicated test desktop"]
async fn installed_desktop_helper_observes_the_selected_window() -> Result<()> {
    let binary = env::var_os("VANORA_DESKTOP_SMOKE_BINARY")
        .map(PathBuf::from)
        .context("set VANORA_DESKTOP_SMOKE_BINARY to the absolute installed executable path")?;
    let title = env::var("VANORA_DESKTOP_SMOKE_WINDOW")
        .context("set VANORA_DESKTOP_SMOKE_WINDOW to the exact fixture window title")?;
    ensure!(
        binary.is_absolute(),
        "the installed binary path must be absolute"
    );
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
    let targets = match helper
        .request(HelperCommand::AvailableTargets, &token)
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
        max_image_width: 320,
        max_image_height: 240,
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

    assert_eq!(frame.mime_type, "image/png");
    let bytes = STANDARD
        .decode(frame.data)
        .context("decode native PNG body")?;
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = Limits::default();
    limits.max_image_width = Some(320);
    limits.max_image_height = Some(240);
    reader.limits(limits);
    let pixels = reader
        .decode()
        .context("decode native PNG pixels")?
        .into_rgba8();
    assert_eq!(pixels.dimensions(), (frame.width, frame.height));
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
