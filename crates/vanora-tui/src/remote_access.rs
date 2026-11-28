//! Remote server sessions and the access panel actions.

use super::*;
use vanora_client::{RemoteServerHttpError, RemoteServerHttpErrorCode};
use vanora_tui_sdk::terminal_io::KeyboardSupport;

pub(crate) async fn choose_remote_session(
    client: &RemoteServerClient,
    access: &RemoteAccess,
    selected_session: Option<&str>,
    create_new: bool,
    workspace: Option<&str>,
) -> Result<String> {
    if selected_session.is_some() && create_new {
        bail!("choose either --session or --new-session");
    }
    if let RemoteAccess::Grant { session_id, .. } = access {
        if create_new || workspace.is_some() {
            bail!("session grants cannot create sessions or select workspaces");
        }
        if let Some(selected_session) = selected_session
            && selected_session != session_id
        {
            bail!("this bearer token only grants access to session {session_id}");
        }
        return Ok(session_id.clone());
    }
    if let Some(session_id) = selected_session {
        if session_id.trim().is_empty() {
            bail!("--session must not be empty");
        }
        return Ok(session_id.to_owned());
    }
    if create_new {
        return create_remote_session(client, workspace).await;
    }

    let sessions = match workspace {
        Some(path) => client
            .list_workspace_sessions(path)
            .await?
            .into_iter()
            .map(|summary| summary.session_id)
            .collect(),
        None => client.list_sessions().await?,
    };
    match sessions.as_slice() {
        [] => {
            println!("No remote sessions found; creating one.");
            create_remote_session(client, workspace).await
        }
        [session_id] => {
            println!("Attaching to remote session {session_id}");
            Ok(session_id.clone())
        }
        _ if !io::stdin().is_terminal() => {
            bail!("the server has multiple sessions; pass --session <ID> or --new-session")
        }
        _ => {
            println!("Remote sessions:");
            for (index, session_id) in sessions.iter().enumerate() {
                println!("  {}  {}", index + 1, session_id);
            }
            println!("Enter a number or session ID, or n to create a new session.");
            loop {
                print!("Session> ");
                io::stdout()
                    .flush()
                    .context("flush remote session prompt")?;
                let mut choice = String::new();
                if io::stdin()
                    .read_line(&mut choice)
                    .context("read remote session choice")?
                    == 0
                {
                    bail!("no remote session was selected");
                }
                let choice = choice.trim();
                if choice.eq_ignore_ascii_case("n") || choice.eq_ignore_ascii_case("new") {
                    return create_remote_session(client, workspace).await;
                }
                if let Some(session_id) = sessions.iter().find(|id| id.as_str() == choice) {
                    return Ok(session_id.clone());
                }
                if let Ok(index) = choice.parse::<usize>()
                    && let Some(session_id) = index.checked_sub(1).and_then(|i| sessions.get(i))
                {
                    return Ok(session_id.clone());
                }
                println!("Choose one of the listed numbers or IDs, or enter n.");
            }
        }
    }
}

async fn create_remote_session(
    client: &RemoteServerClient,
    workspace: Option<&str>,
) -> Result<String> {
    match workspace {
        Some(path) => client.create_workspace_session(path).await,
        None => client.create_session().await,
    }
}

pub(crate) async fn review_startup_workspace(
    client: &RemoteServerClient,
    host: Option<&str>,
    workspace: vanora_protocol::workspace::WorkspaceTrustStatus,
    keyboard_support: KeyboardSupport,
) -> Result<()> {
    if workspace.trusted.is_none() && io::stdin().is_terminal() && io::stdout().is_terminal() {
        let path = workspace.path;
        let trusted =
            trust_prompt::prompt_workspace(host.unwrap_or("Remote Core"), &path, keyboard_support)?;
        client.set_host_workspace_trust(&path, trusted).await?;
    }
    Ok(())
}

pub(crate) async fn open_access_panel(
    client: &RemoteServerClient,
    identity: RemoteAccess,
    session_id: String,
) -> AccessPanel {
    let mut panel = AccessPanel {
        identity,
        session_id,
        grants: Vec::new(),
        selected: 0,
        created_token: None,
        confirmation: None,
        status: String::new(),
    };
    match &panel.identity {
        RemoteAccess::Owner => match client.list_session_grants(&panel.session_id).await {
            Ok(grants) => {
                panel.grants = grants;
                panel.status = format!("Loaded {} active grant(s)", panel.grants.len());
            }
            Err(error) => {
                panel.status = format!("Could not load grants: {error:#}");
            }
        },
        RemoteAccess::Grant { permission, .. } => {
            panel.status = format!("Guest access · {} permission", permission);
        }
        RemoteAccess::Paired { .. } => panel.status = "Paired LAN device".to_owned(),
    }
    panel
}

pub(crate) async fn handle_access_action(
    panel: &mut AccessPanel,
    action: AccessAction,
    client: &RemoteServerClient,
) {
    match action {
        AccessAction::Close => {}
        AccessAction::Refresh => {
            if !matches!(&panel.identity, RemoteAccess::Owner) {
                return;
            }
            match client.list_session_grants(&panel.session_id).await {
                Ok(grants) => {
                    panel.grants = grants;
                    panel.selected = panel.selected.min(panel.grants.len().saturating_sub(1));
                    panel.status = format!("Loaded {} active grant(s)", panel.grants.len());
                }
                Err(error) => panel.status = format!("Could not load grants: {error:#}"),
            }
        }
        AccessAction::Create(permission) => {
            create_grant(panel, client, permission, false).await;
        }
        AccessAction::MoveUp => {
            panel.selected = panel.selected.saturating_sub(1);
        }
        AccessAction::MoveDown => {
            panel.selected = (panel.selected + 1).min(panel.grants.len().saturating_sub(1));
        }
        AccessAction::BeginRevoke => {
            if !matches!(&panel.identity, RemoteAccess::Owner) {
                return;
            }
            if let Some(grant) = panel.grants.get(panel.selected) {
                panel.confirmation = Some(AccessConfirmation::Revoke(grant.grant_id.clone()));
                panel.status = format!(
                    "Revoke grant {}? Press y to confirm or n to cancel",
                    grant.grant_id
                );
            } else {
                panel.status = "Select an active grant to revoke".to_owned();
            }
        }
        AccessAction::Confirm => match panel.confirmation.take() {
            Some(AccessConfirmation::Revoke(grant_id)) => {
                match client.revoke_session_grant(&grant_id).await {
                    Ok(()) => {
                        panel.grants.retain(|grant| grant.grant_id != grant_id);
                        panel.selected = panel.selected.min(panel.grants.len().saturating_sub(1));
                        panel.status = format!("Revoked grant {grant_id}");
                    }
                    Err(error) => {
                        panel.status = format!("Could not revoke grant {grant_id}: {error:#}");
                    }
                }
            }
            Some(AccessConfirmation::SharePersonalDesktopHistory(permission)) => {
                create_grant(panel, client, permission, true).await;
            }
            None => {}
        },
        AccessAction::CancelConfirmation => match panel.confirmation.take() {
            Some(AccessConfirmation::Revoke(_)) => {
                panel.status = "Grant revocation cancelled".to_owned();
            }
            Some(AccessConfirmation::SharePersonalDesktopHistory(_)) => {
                panel.status = "Grant creation cancelled".to_owned();
            }
            None => {}
        },
        AccessAction::AcknowledgeToken => {
            panel.created_token = None;
            panel.status = "Token dismissed · create another share grant when ready".to_owned();
        }
    }
}

async fn create_grant(
    panel: &mut AccessPanel,
    client: &RemoteServerClient,
    permission: RemoteGrantPermission,
    confirmed: bool,
) {
    if !matches!(&panel.identity, RemoteAccess::Owner) {
        return;
    }
    if panel.created_token.is_some() {
        panel.status =
            "Copy or record the visible token, then press c before creating another".to_owned();
        return;
    }
    let response = if confirmed {
        client
            .create_session_grant_confirming_personal_desktop_history(
                &panel.session_id,
                permission,
                None,
            )
            .await
    } else {
        client
            .create_session_grant(&panel.session_id, permission)
            .await
    };
    match response {
        Ok(created) => {
            panel.grants.push(created.grant.clone());
            panel.selected = panel.grants.len().saturating_sub(1);
            panel.status = format!("Created {permission} grant · bearer token shown below once");
            panel.created_token = Some(created);
        }
        Err(error)
            if !confirmed
                && error
                    .downcast_ref::<RemoteServerHttpError>()
                    .and_then(RemoteServerHttpError::code)
                    == Some(
                        RemoteServerHttpErrorCode::PersonalDesktopHistoryConfirmationRequired,
                    ) =>
        {
            panel.confirmation = Some(AccessConfirmation::SharePersonalDesktopHistory(permission));
            panel.status = "Confirm sharing personal desktop history".to_owned();
        }
        Err(error) => panel.status = format!("Could not create grant: {error:#}"),
    }
}
