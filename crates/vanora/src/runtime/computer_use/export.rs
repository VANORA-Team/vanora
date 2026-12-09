//! User-authorized screenshot retention on the execution host.

use std::{collections::HashSet, path::Component};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::Deserialize;
use vanora_protocol::computer_use::Preview;

use super::*;
use crate::runtime::{model::ToolCall, permissions::SessionPermissions, tool_fs::ToolWorkspace};

pub(crate) struct ExportContext<'a> {
    pub(crate) workspace: &'a ToolWorkspace,
    pub(crate) workspace_path: &'a Path,
    pub(crate) permissions: &'a SessionPermissions,
    pub(crate) session_allowed_tools: &'a HashSet<String>,
    pub(crate) interaction: Option<&'a InteractionClient>,
    pub(crate) cancellation: &'a CancellationToken,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ExportRequest {
    action: ExportAction,
    desktop_session_id: String,
    frame_id: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExportAction {
    Export,
}

impl DesktopTool {
    pub(crate) async fn export_frame(
        &self,
        input: &Value,
        context: ExportContext<'_>,
    ) -> Result<Value, Failure> {
        let request: ExportRequest = serde_json::from_value(input.clone())
            .map_err(|_| invalid_export("Invalid computer_use export arguments."))?;
        request.validate_path()?;
        let active = self
            .active
            .as_ref()
            .filter(|active| active.lease.id == request.desktop_session_id)
            .ok_or_else(closed_export)?;
        let observation = active.lease.observation().ok_or_else(user_paused)?;
        let lease = &active.lease.cancellation;
        let approval = &context.permissions.approval_lifetime;
        tokio::select! {
            biased;
            _ = context.cancellation.cancelled() => Err(cancelled_export()),
            _ = approval.cancelled() => Err(cancelled_export()),
            _ = lease.cancelled() => Err(closed_export()),
            _ = observation.cancellation.cancelled() => Err(user_paused()),
            result = export_current(self, active, request, &context, &observation) => result,
        }
    }
}

async fn export_current(
    desktop: &DesktopTool,
    active: &ActiveDesktop,
    request: ExportRequest,
    context: &ExportContext<'_>,
    observation: &ObservationPermit,
) -> Result<Value, Failure> {
    let latest = desktop.control.subscribe();
    request.frame(latest.borrow().as_ref())?;

    let file_call = ToolCall {
        id: String::new(),
        name: "write".to_owned(),
        input: json!({"path": request.path}),
        arguments_error: None,
    };
    // One explicit user decision can satisfy a file ask rule as well as consent to retain this
    // frame. A delegated approval can never grant retention, and a file deny still wins.
    crate::runtime::tools::authorize_without_wait(
        &file_call,
        context.workspace_path,
        context.permissions,
        context.session_allowed_tools,
    )
    .map_err(|error| Failure::new(ErrorCode::PermissionDenied, error.to_string()))?;

    let workspace = context.workspace;
    let path = workspace
        .file_system
        .resolve_for_write(&workspace.root, &request.path)
        .await
        .map_err(export_file_error)?;
    crate::runtime::tools::ensure_target_not_protected(&path)
        .map_err(|error| Failure::new(ErrorCode::PermissionDenied, error.to_string()))?;

    let Some(interaction) = context.interaction else {
        return Err(Failure::new(
            ErrorCode::PermissionDenied,
            "Saving a desktop screenshot requires an interactive user confirmation.",
        ));
    };
    let answer = interaction
        .request(InteractionKind::Permission {
            tool_name: TOOL_NAME.to_owned(),
            input: json!({"action":"export", "path":request.path, "frameId":request.frame_id}),
            reason: Some(format!(
                "Save this desktop screenshot to {:?} in the workspace. The new PNG remains after the desktop grant closes.",
                request.path,
            )),
            prefix_rule: None,
            requested_by: None,
            owner_only: false,
        })
        .await;
    if !matches!(
        answer,
        Ok(InteractionResponse::Permission(
            PermissionDecision::AllowOnce | PermissionDecision::AllowSession
        ))
    ) {
        return Err(Failure::new(
            ErrorCode::PermissionDenied,
            "The user did not approve saving this desktop screenshot.",
        ));
    }

    let _guard = workspace.lock_path(&path).await;
    if workspace
        .file_system
        .resolve_for_write(&workspace.root, &request.path)
        .await
        .map_err(export_file_error)?
        != path
    {
        return Err(invalid_export(
            "The destination changed while awaiting confirmation.",
        ));
    }
    let current = timeout(
        GRANT_CHECK_TIMEOUT,
        active.request(
            Request::Status {
                desktop_session_id: request.desktop_session_id.clone(),
            },
            context.cancellation,
        ),
    )
    .await;
    let Ok(Ok(HelperReply::Result {
        result: Reply::Session { session, .. },
    })) = current
    else {
        return Err(closed_export());
    };
    if session.state != SessionState::Active
        || session.desktop_session_id != request.desktop_session_id
    {
        return Err(closed_export());
    }
    let bytes = {
        let latest = latest.borrow();
        let preview = request.frame(latest.as_ref())?;
        if preview.target_id.as_deref() != session.target.as_ref().map(|target| target.id.as_str())
        {
            return Err(stale_export());
        }
        STANDARD
            .decode(&preview.frame.data)
            .ok()
            .filter(|bytes| bytes.starts_with(b"\x89PNG\r\n\x1a\n"))
            .ok_or_else(|| invalid_export("The desktop helper did not return a valid PNG."))?
    };
    workspace
        .file_system
        .create_private(
            &workspace.root,
            &path,
            bytes,
            &[
                context.cancellation,
                &context.permissions.approval_lifetime,
                &active.lease.cancellation,
                &observation.cancellation,
            ],
        )
        .await
        .map_err(export_file_error)?;
    Ok(json!({"type":"exported", "path":request.path}))
}

impl ExportRequest {
    fn validate_path(&self) -> Result<(), Failure> {
        let ExportAction::Export = self.action;
        let path = Path::new(&self.path);
        let relative = path
            .components()
            .all(|component| matches!(component, Component::Normal(_) | Component::CurDir));
        if !relative
            || self.path.len() > 4096
            || self.path.starts_with(['@', '~'])
            || self.path.contains(':')
            || self.path.chars().any(char::is_control)
            || !path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("png"))
        {
            return Err(invalid_export("Use a workspace-relative PNG path."));
        }
        Ok(())
    }

    fn frame<'a>(&self, preview: Option<&'a Preview>) -> Result<&'a Preview, Failure> {
        preview
            .filter(|preview| {
                preview.desktop_session_id == self.desktop_session_id
                    && preview.frame.frame_id == self.frame_id
                    && preview.frame.mime_type == "image/png"
            })
            .ok_or_else(stale_export)
    }
}

fn invalid_export(message: &str) -> Failure {
    Failure::new(ErrorCode::InvalidRequest, message)
}

fn stale_export() -> Failure {
    Failure::new(
        ErrorCode::FrameStale,
        "Only the latest screenshot of the active desktop can be saved.",
    )
}

fn closed_export() -> Failure {
    Failure::new(ErrorCode::SessionClosed, "The desktop session is closed.")
}

fn cancelled_export() -> Failure {
    Failure::new(
        ErrorCode::Cancelled,
        "Saving the desktop screenshot was cancelled.",
    )
}

fn export_file_error(error: anyhow::Error) -> Failure {
    Failure::new(
        ErrorCode::InvalidRequest,
        format!("Cannot save the desktop screenshot. {error:#}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use vanora_protocol::computer_use::Frame;

    #[test]
    fn export_requires_a_relative_png_and_the_current_lease_and_frame() -> Result<()> {
        let mut request = serde_json::from_value::<ExportRequest>(json!({
            "action": "export", "desktopSessionId": "desktop", "frameId": "frame",
            "path": "artifacts/actual rendering.PNG"
        }))?;
        request.validate_path()?;
        for invalid in [
            "../out.png",
            "/out.png",
            "~/out.png",
            "@/out.png",
            "a.png:stream.png",
            "out.jpeg",
        ] {
            request.path = invalid.to_owned();
            assert_eq!(
                request.validate_path().unwrap_err().code,
                ErrorCode::InvalidRequest
            );
        }

        let mut preview = Preview {
            desktop_session_id: "desktop".to_owned(),
            target_id: Some("window".to_owned()),
            frame: Frame {
                frame_id: "frame".to_owned(),
                width: 1,
                height: 1,
                mime_type: "image/png".to_owned(),
                data: String::new(),
            },
        };
        request.frame(Some(&preview))?;
        preview.frame.frame_id = "new frame".to_owned();
        assert_eq!(
            request.frame(Some(&preview)).err().unwrap().code,
            ErrorCode::FrameStale
        );
        preview.frame.frame_id = "frame".to_owned();
        preview.desktop_session_id = "new desktop".to_owned();
        assert_eq!(
            request.frame(Some(&preview)).err().unwrap().code,
            ErrorCode::FrameStale
        );
        Ok(())
    }

    #[tokio::test]
    async fn private_artifact_is_published_once_and_never_replaces_a_file() -> Result<()> {
        let temporary = tempfile::tempdir()?;
        let workspace = ToolWorkspace::local(temporary.path())?;
        let fs = &workspace.file_system;
        let path = fs
            .resolve_for_write(&workspace.root, "proof/window.png")
            .await?;
        let token = CancellationToken::new();
        fs.create_private(&workspace.root, &path, b"first".to_vec(), &[&token])
            .await?;
        assert!(
            fs.create_private(&workspace.root, &path, b"second".to_vec(), &[&token])
                .await
                .is_err()
        );
        let destination = temporary.path().join("proof/window.png");
        assert_eq!(std::fs::read(&destination)?, b"first");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(destination)?.permissions().mode() & 0o077,
                0
            );
        }
        let cancelled = fs
            .resolve_for_write(&workspace.root, "cancelled.png")
            .await?;
        token.cancel();
        assert!(
            fs.create_private(
                &workspace.root,
                &cancelled,
                b"unapproved".to_vec(),
                &[&token]
            )
            .await
            .is_err()
        );
        assert!(!temporary.path().join("cancelled.png").exists());
        Ok(())
    }
}
