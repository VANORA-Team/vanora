use std::path::Path;

use tokio::sync::oneshot;

use super::*;

const EVENT_TIMEOUT: Duration = Duration::from_secs(4);
const POLL_INTERVAL: Duration = Duration::from_millis(20);

#[tokio::test]
#[ignore = "requires installed Vanora and the focused WinForms fixture on a dedicated Windows desktop"]
async fn installed_windows_takeover_releases_the_native_key() -> Result<()> {
    let (binary, mut args, title) = installed_fixture()?;
    let events = env::var_os("VANORA_DESKTOP_SMOKE_KEY_EVENTS")
        .map(PathBuf::from)
        .context("run Windows smoke.ps1 to create the key event fixture")?;
    ensure!(
        events.is_absolute(),
        "the key event log path must be absolute"
    );
    let initial = key_log(&events)?;
    assert_eq!(initial.lines().collect::<Vec<_>>(), ["keys-ready"]);

    args.push(OsString::from("helper"));
    let token = CancellationToken::new();
    let mut helper = Transport::start(&binary, &args, &token).await?;
    let checked =
        verify_installed_takeover(&mut helper, &title, &events, initial.len(), &token).await;
    // Close input and wait for the helper to release its desktop even after a failed check.
    let shutdown = stop(helper).await;
    checked?;
    shutdown
}

async fn verify_installed_takeover(
    helper: &mut Transport,
    title: &str,
    events: &Path,
    start: usize,
    token: &CancellationToken,
) -> Result<()> {
    let target = find_target(helper, title, token).await?;
    let session_id = "installed-windows-takeover";
    let grant = Grant {
        desktop_session_id: session_id.to_owned(),
        scope: Scope::TestDesktop,
        access: Access::Control,
        clipboard_write: false,
        max_image_width: MAX_WIDTH,
        max_image_height: MAX_HEIGHT,
    };
    result(helper.request(HelperCommand::Open { grant }, token).await?)?;
    let pause = helper
        .enable_pause(session_id.to_owned())
        .context("the installed helper does not support takeover")?;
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
                token,
            )
            .await?,
    )?
    else {
        bail!("the installed helper did not capture the Windows key fixture");
    };
    assert_eq!(session.target.as_ref(), Some(&target));
    assert!(session.capabilities.keyboard);
    pixels(&before)?;

    let keypress = |frame: &Frame, hold_ms, observe_after| Request::Act {
        desktop_session_id: session_id.to_owned(),
        frame_id: frame.frame_id.clone(),
        actions: vec![Action::Keypress {
            key: "F2".to_owned(),
            modifiers: Vec::new(),
            hold_ms,
        }],
        observe_after,
    };
    let (action_reply, pause_reply) = {
        let mut current = Box::pin(helper.execute(keypress(&before, 8000, true), token));
        let down = tokio::select! {
            biased;
            early = &mut current => bail!("the key hold stopped before the fixture saw F2 down: {early:?}"),
            event = wait_for_key(events, start, "f2-down") => event,
        };
        let (ticket, acknowledgement) = oneshot::channel();
        // Drain both requests even when the fixture fails to report key-down.
        let queued = pause.try_send(ticket);
        let action = current.await;
        queued.context("queue owner pause while the native key is held")?;
        let paused = timeout(EVENT_TIMEOUT, acknowledgement)
            .await
            .context("wait for installed helper pause acknowledgement")??;
        down?;
        (action?, paused)
    };
    let released = wait_for_key(events, start, "f2-up").await?;
    let Reply::Act {
        result: interrupted,
    } = result(action_reply)?
    else {
        bail!("the installed helper did not return the interrupted key action");
    };
    assert_eq!(interrupted.completed_actions, 0);
    assert_eq!(interrupted.delivery, Delivery::Unknown);
    assert_eq!(
        interrupted.error.as_ref().map(|error| error.code),
        Some(ErrorCode::UserPaused)
    );
    assert!(interrupted.frame.is_none());
    let Reply::Session {
        session,
        frame: None,
    } = result(pause_reply)?
    else {
        bail!("pause did not acknowledge a retained grant with its frame cleared");
    };
    assert_eq!(session.desktop_session_id, session_id);
    assert_eq!(session.state, SessionState::Paused);
    assert_eq!(session.capabilities, Capabilities::default());

    let blocked = result(
        helper
            .execute(
                Request::Observe {
                    desktop_session_id: session_id.to_owned(),
                    crop: None,
                },
                token,
            )
            .await?,
    )
    .expect_err("the paused Windows grant allowed a model screenshot");
    assert_eq!(blocked.downcast::<Failure>()?.code, ErrorCode::UserPaused);

    let Reply::Session {
        session,
        frame: Some(fresh),
    } = result(
        helper
            .request(
                HelperCommand::Resume {
                    desktop_session_id: session_id.to_owned(),
                },
                token,
            )
            .await?,
    )?
    else {
        bail!("the installed helper did not resume with a fresh frame");
    };
    assert_eq!(session.desktop_session_id, session_id);
    assert_eq!(session.state, SessionState::Active);
    assert_eq!(session.target.as_ref(), Some(&target));
    assert!(session.capabilities.keyboard);
    assert_ne!(before.frame_id, fresh.frame_id);
    pixels(&fresh)?;

    let Reply::Act { result: stale } =
        result(helper.execute(keypress(&before, 0, false), token).await?)?
    else {
        bail!("the installed helper did not report the stale frame result");
    };
    assert_eq!(stale.delivery, Delivery::NotSent);
    assert_eq!(
        stale.error.as_ref().map(|error| error.code),
        Some(ErrorCode::FrameStale)
    );
    assert_eq!(key_log(events)?, released);

    let Reply::Act { result: completed } =
        result(helper.execute(keypress(&fresh, 0, false), token).await?)?
    else {
        bail!("the installed helper did not report the resumed key action");
    };
    assert_eq!(completed.outcome, ActionOutcome::Completed);
    assert_eq!(completed.delivery, Delivery::Sent);
    let final_log = wait_for_key(events, released.len(), "f2-up").await?;
    assert_eq!(
        final_log[released.len()..].lines().collect::<Vec<_>>(),
        ["f2-down", "f2-up"]
    );

    let Reply::Session { session, .. } = result(
        helper
            .execute(
                Request::Close {
                    desktop_session_id: session_id.to_owned(),
                },
                token,
            )
            .await?,
    )?
    else {
        bail!("the installed helper did not close the Windows grant");
    };
    assert_eq!(session.state, SessionState::Closed);
    Ok(())
}

fn key_log(events: &Path) -> Result<String> {
    std::fs::read_to_string(events).context("read the Windows key fixture event log")
}

async fn wait_for_key(events: &Path, offset: usize, marker: &str) -> Result<String> {
    timeout(EVENT_TIMEOUT, async {
        loop {
            let log = key_log(events)?;
            let tail = log
                .get(offset..)
                .context("the Windows key event log changed unexpectedly")?;
            if tail.lines().any(|line| line == marker) {
                return Ok(log);
            }
            sleep(POLL_INTERVAL).await;
        }
    })
    .await
    .with_context(|| format!("the Windows fixture did not report {marker}"))?
}
