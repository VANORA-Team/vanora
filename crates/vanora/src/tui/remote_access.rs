//! Remote server sessions and the access panel actions.

use super::*;
use crate::client::{RemoteServerHttpError, RemoteServerHttpErrorCode};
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

/// Returns false if the user left the prompt without choosing a mode.
pub(crate) async fn review_startup_workspace(
    client: &RemoteServerClient,
    host: Option<&str>,
    workspace: crate::protocol::workspace::WorkspaceTrustStatus,
    keyboard_support: KeyboardSupport,
) -> Result<bool> {
    if workspace.trusted.is_none() && io::stdin().is_terminal() && io::stdout().is_terminal() {
        let path = workspace.path;
        let Some(trusted) =
            trust_prompt::prompt_workspace(host.unwrap_or("Remote Core"), &path, keyboard_support)?
        else {
            return Ok(false);
        };
        client.set_host_workspace_trust(&path, trusted).await?;
    }
    Ok(true)
}

pub(crate) async fn open_access_panel(
    client: &RemoteServerClient,
    identity: RemoteAccess,
    session_id: String,
    participants: Vec<crate::protocol::SessionParticipant>,
) -> AccessPanel {
    let mut panel = AccessPanel {
        identity,
        session_id,
        grants: Vec::new(),
        participants,
        selected: 0,
        created_token: None,
        naming: None,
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
            create_grant(panel, client, permission, None, false).await;
        }
        AccessAction::BeginNamedCreate(permission) => {
            if !matches!(&panel.identity, RemoteAccess::Owner) {
                return;
            }
            if panel.created_token.is_some() {
                panel.status =
                    "Copy or record the visible token, then press c before creating another"
                        .to_owned();
                return;
            }
            panel.naming = Some((permission, String::new()));
            panel.status = format!(
                "Type optional participant name for {permission} grant, Enter create, Esc cancel"
            );
        }
        AccessAction::NameChar(ch) => {
            if let Some((_, draft)) = panel.naming.as_mut()
                && draft.chars().count() < crate::protocol::MAX_PARTICIPANT_NAME_CHARS
            {
                draft.push(ch);
            }
        }
        AccessAction::NameBackspace => {
            if let Some((_, draft)) = panel.naming.as_mut() {
                draft.pop();
            }
        }
        AccessAction::SubmitName => {
            if let Some((permission, draft)) = panel.naming.take() {
                let participant_name = (!draft.trim().is_empty()).then(|| draft.trim().to_owned());
                create_grant(panel, client, permission, participant_name, false).await;
            }
        }
        AccessAction::CancelName => {
            panel.naming = None;
            panel.status = "Grant creation cancelled".to_owned();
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
            Some(AccessConfirmation::SharePersonalDesktopHistory(permission, participant_name)) => {
                create_grant(panel, client, permission, participant_name, true).await;
            }
            None => {}
        },
        AccessAction::CancelConfirmation => match panel.confirmation.take() {
            Some(AccessConfirmation::Revoke(_)) => {
                panel.status = "Grant revocation cancelled".to_owned();
            }
            Some(AccessConfirmation::SharePersonalDesktopHistory(_, _)) => {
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
    participant_name: Option<String>,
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
    if let Some(name) = participant_name.as_deref()
        && let Err(reason) = crate::protocol::validate_participant_name(name)
    {
        panel.status = format!("Invalid participant name: {reason}");
        return;
    }
    let response = client
        .create_session_grant_with_options(
            &panel.session_id,
            permission,
            None,
            participant_name.as_deref(),
            confirmed,
        )
        .await;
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
            panel.confirmation = Some(AccessConfirmation::SharePersonalDesktopHistory(
                permission,
                participant_name,
            ));
            panel.status = "Confirm sharing personal desktop history".to_owned();
        }
        Err(error) => panel.status = format!("Could not create grant: {error:#}"),
    }
}
