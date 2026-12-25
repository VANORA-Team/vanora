//! Tool authorization, approval routing, and protected paths.

use super::*;
use crate::runtime::{
    permissions::RuleAction,
    sandbox::resources::{PreparedResources, REQUEST_PERMISSIONS, ScopedGrant},
    tool_fs::{PathNotFound, resolved_workspace_path},
};

fn uses_resources(call: &ToolCall, permissions: &SessionPermissions) -> bool {
    call.name == "bash"
        && permissions.resources.active()
        && call.input["desktopSessionId"].is_null()
        && sandbox_permissions(&call.input).unwrap_or("use_default") == "use_default"
}

pub(super) fn valid_action_review_target(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name != crate::runtime::action_review::TOOL_NAME
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Direct RPC commands are submitted by the user, not the model. They can reuse
/// grants but have no channel for a new approval or automatic review.
pub(crate) fn authorize_direct_bash(
    call: &ToolCall,
    root: &Path,
    permissions: &SessionPermissions,
    grants: &HashSet<String>,
) -> Result<()> {
    let (_, pending) = check_authorization(call, root, permissions, grants, Origin::User)?;
    if let Some(pending) = pending {
        bail!(
            "capability_unavailable: direct bash requires permission ({}), but no interaction frontend is connected",
            pending.reason
        );
    }
    Ok(())
}

/// `call` with the paths that only the session's shell understands as the
/// system spells them (see [`ToolShell::native_path`]).
///
/// This comes before any decision about the call, so permission rules, the
/// approval request and the tool itself all judge the file that is opened.
///
/// [`ToolShell::native_path`]: crate::runtime::tool_shell::ToolShell::native_path
fn with_native_paths<'a>(
    call: &'a ToolCall,
    permissions: &SessionPermissions,
) -> std::borrow::Cow<'a, ToolCall> {
    let shell =
        crate::runtime::tool_shell::ToolShell::for_confinement(permissions.command_confinement());
    let mut native = Vec::new();
    for pointer in path_arguments(call) {
        if let Some(path) = call.input.pointer(&pointer).and_then(Value::as_str)
            && let Some(path) = shell.native_path(path)
        {
            native.push((pointer, path));
        }
    }
    if native.is_empty() {
        return std::borrow::Cow::Borrowed(call);
    }
    let mut call = call.clone();
    for (pointer, path) in native {
        if let Some(argument) = call.input.pointer_mut(&pointer) {
            *argument = Value::String(path);
        }
    }
    std::borrow::Cow::Owned(call)
}

/// Where the arguments of `call` can name files and folders of this machine,
/// as JSON pointers.
fn path_arguments(call: &ToolCall) -> Vec<String> {
    let entries = |field: &str| call.input[field].as_array().map_or(0, Vec::len);
    match call.name.as_str() {
        "read" | "write" | "edit" | "ls" | "find" | "grep" | "lsp" | "image_generate" => {
            vec!["/path".to_owned()]
        }
        "lsp_diagnostics" => std::iter::once("/path".to_owned())
            .chain((0..entries("paths")).map(|index| format!("/paths/{index}")))
            .collect(),
        "agent" => std::iter::once("/cwd".to_owned())
            .chain(["tasks", "chain"].into_iter().flat_map(|field| {
                (0..entries(field)).map(move |index| format!("/{field}/{index}/cwd"))
            }))
            .collect(),
        _ => Vec::new(),
    }
}

/// Authorize calls that can proceed without a review or user decision.
pub(crate) fn authorize_without_wait(
    call: &ToolCall,
    root: &Path,
    permissions: &SessionPermissions,
    session_allowed_tools: &HashSet<String>,
) -> Result<Option<AuthorizedCall>> {
    let call = &*with_native_paths(call, permissions);
    let (boundary, pending) = check_authorization(
        call,
        root,
        permissions,
        session_allowed_tools,
        Origin::Agent,
    )?;
    Ok((pending.is_none() && !uses_resources(call, permissions))
        .then(|| AuthorizedCall::new(call, permissions, boundary)))
}

pub(crate) async fn authorize(
    call: &ToolCall,
    root: &Path,
    permissions: &mut SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    reviewer: Option<&dyn AutoReviewer>,
) -> Result<AuthorizedCall> {
    let call = &*with_native_paths(call, permissions);
    let (boundary, grant) = tokio::select! {
        biased;
        _ = permissions.approval_lifetime.cancelled() => bail!("the session's permission settings changed"),
        result = authorize_current(
            call,
            root,
            permissions,
            interaction,
            session_allowed_tools,
            cancellation,
            reviewer,
        ) => result?,
    };
    let mut authorized = AuthorizedCall::new(call, permissions, boundary);
    authorized.scoped_grant = if uses_resources(call, permissions)
        && interaction.is_some_and(InteractionClient::supports_sandbox_review)
    {
        let snapshot = permissions.clone();
        let root = root.to_owned();
        let command = string_arg(&call.input, "command")?.to_owned();
        Some(Arc::new(
            tokio::task::spawn_blocking(move || {
                ScopedGrant::for_default(command, &root, &snapshot)
            })
            .await??,
        ))
    } else {
        grant
    };
    Ok(authorized)
}

async fn authorize_current(
    call: &ToolCall,
    root: &Path,
    permissions: &SessionPermissions,
    interaction: Option<&InteractionClient>,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
    reviewer: Option<&dyn AutoReviewer>,
) -> Result<(Boundary, Option<Arc<ScopedGrant>>)> {
    let (boundary, pending) = check_authorization(
        call,
        root,
        permissions,
        session_allowed_tools,
        Origin::Agent,
    )?;
    let Some(pending) = pending else {
        return Ok((boundary, None));
    };

    if let Some((command, resources)) = pending.scoped {
        let interaction = interaction
            .filter(|client| client.supports_sandbox_review())
            .context(
                "capability_unavailable: the client cannot review additional sandbox permissions",
            )?;
        let cwd = root.to_path_buf();
        let snapshot = permissions.clone();
        let grant = tokio::task::spawn_blocking(move || {
            ScopedGrant::prepare(command, resources, &cwd, &snapshot)
        })
        .await
        .context("sandbox resource preflight failed")??;
        let request = InteractionKind::Permission {
            tool_name: call.name.clone(),
            input: grant.scope.approval_input(&call.input),
            reason: Some(pending.reason),
            prefix_rule: None,
            requested_by: None,
            owner_only: true,
            once_only: true,
        };
        let client = interaction.for_tool_call(&call.id);
        let response = tokio::select! {
            biased;
            _ = cancellation.cancelled() => bail!("Operation aborted"),
            response = client.request(request) => response.context("approval_denied: scoped approval failed")?,
        };
        if !matches!(
            response,
            InteractionResponse::Permission(PermissionDecision::AllowScopedOnce)
        ) {
            bail!("approval_denied: sandbox resources were not approved for this command");
        }
        return Ok((boundary, Some(Arc::new(grant))));
    }

    if let (Some(review_boundary), Some(reviewer)) = (pending.review_boundary, reviewer) {
        let permission_call =
            PermissionCall::with_paths(&call.name, &call.input, &pending.patch_paths);
        let request = ReviewRequest::new(
            &permission_call,
            review_boundary,
            permissions.effective_axes(),
        )
        .with_workspace(root)
        .with_task(permissions.review_task.clone());
        match reviewer.review(&request).await {
            ReviewDecision::Allow => return Ok((boundary, None)),
            ReviewDecision::Ask => {}
            ReviewDecision::Deny if call.name == "bash" => {
                bail!("approval_denied: automatic review denied the tool call")
            }
            ReviewDecision::Deny => bail!("automatic review denied the tool call"),
        }
    }

    request_permission(
        call,
        interaction,
        pending,
        session_allowed_tools,
        cancellation,
    )
    .await?;
    Ok((boundary, None))
}

struct PendingAuthorization {
    once_only: bool,
    scoped: Option<(String, AdditionalPermissions)>,
    permission_key: String,
    reason: String,
    prefix: Option<ProposedExecGrant>,
    review_boundary: Option<Boundary>,
    /// Every file of a call that names several of them.
    patch_paths: Vec<String>,
}

pub(super) async fn request_resources(
    input: &Value,
    root: &Path,
    permissions: &mut SessionPermissions,
    interaction: Option<&InteractionClient>,
    cancellation: &CancellationToken,
) -> Result<Value> {
    let client = interaction
        .filter(|client| client.supports_sandbox_review())
        .context("capability_unavailable: the client cannot review sandbox permissions")?;
    if !input.as_object().is_some_and(|fields| {
        fields
            .keys()
            .all(|field| matches!(field.as_str(), "justification" | "additionalPermissions"))
    }) || !input["justification"]
        .as_str()
        .is_some_and(|reason| !reason.trim().is_empty())
    {
        bail!("invalid_request: provide only a non-empty justification and additionalPermissions");
    }
    let additional = AdditionalPermissions::parse(&input["additionalPermissions"])
        .context("invalid_request")?
        .context("invalid_request: provide at least one sandbox resource")?;
    let root = root.to_owned();
    let snapshot = permissions.clone();
    let scope = tokio::task::spawn_blocking(move || {
        PreparedResources::prepare(additional, &root, &snapshot)
    })
    .await??;
    scope
        .request(input, permissions, client, cancellation)
        .await
}

fn check_authorization(
    call: &ToolCall,
    root: &Path,
    permissions: &SessionPermissions,
    session_allowed_tools: &HashSet<String>,
    origin: Origin,
) -> Result<(Boundary, Option<PendingAuthorization>)> {
    if permissions.approval_lifetime.is_cancelled() {
        bail!("the session's permission settings changed");
    }
    if call.name == "web_search" && !permissions.web_search.enabled() {
        bail!("web_search is disabled");
    }
    if call.name == "write_stdin"
        && (call.input.get("sandboxPermissions").is_some()
            || call.input.get("additionalPermissions").is_some())
    {
        bail!(
            "invalid_request: write_stdin inherits the running command's permissions; omit sandboxPermissions and additionalPermissions"
        );
    }
    // A session or prefix grant can only cover a valid command.
    let mut scoped = None;
    if call.name == "bash" {
        let args = bash::validate_arguments(&call.input).context("invalid_request")?;
        if !matches!(origin, Origin::User) {
            bash::validate_model_command(args.command, permissions.command_confinement())
                .context("policy_denied")?;
        }
        if let BashPermissionRequest::Scoped(resources) = args.permissions {
            scoped = Some((args.command.to_owned(), resources));
        }
    }
    if call.name == "exit_plan_mode" {
        let permission_call = PermissionCall::new(&call.name, &call.input);
        if let Some(rule) = permissions.rules.deny_match(&permission_call) {
            bail!("denied by permission rule {rule}");
        }
        if !permissions.plan.is_active() {
            bail!("exit_plan_mode is only available while plan mode is active");
        }
        return Ok((Boundary::InsideSandbox, None));
    }
    if call.name == REQUEST_PERMISSIONS {
        let permission_call = PermissionCall::new(&call.name, &call.input);
        let decision = decide(
            &permission_call,
            &permissions.context(Boundary::InsideSandbox),
        );
        if decision.action == DecisionAction::Deny {
            bail!("policy_denied: {}", decision.reason);
        }
        if !permissions.requestable().any() {
            bail!("policy_denied: this session cannot request additional resources");
        }
        // The resource-specific owner prompts are mandatory even when an
        // ordinary allow rule matches. No command approval can replace them.
        return Ok((Boundary::InsideSandbox, None));
    }
    // Discovery and invocation wrappers have no side effects of their own.
    // Deny and ask rules still apply to them, in addition to the target's checks.
    if matches!(call.name.as_str(), "codemode" | "tool_search" | "tool_call") {
        let permission_call = PermissionCall::new(&call.name, &call.input);
        if let Some(rule) = permissions.rules.deny_match(&permission_call) {
            bail!("denied by permission rule {rule}");
        }
        if permissions.rules.ask_match(&permission_call).is_some() {
            if let Some(denial) = permissions
                .effective_axes()
                .approval
                .approval_denial(crate::runtime::permissions::ApprovalKind::Rule)
            {
                bail!("an ask rule matches this tool ({denial})");
            }
            return Ok((
                Boundary::InsideSandbox,
                Some(PendingAuthorization {
                    once_only: true,
                    scoped: None,
                    permission_key: session_permission_key(
                        call,
                        root,
                        permissions,
                        Boundary::InsideSandbox,
                    ),
                    reason: "an ask rule matches this tool".to_owned(),
                    prefix: None,
                    review_boundary: None,
                    patch_paths: Vec::new(),
                }),
            ));
        }
        return Ok((Boundary::InsideSandbox, None));
    }

    // A patch carries its paths inside its own text, so every one of them has to
    // reach the rules and the boundary: judging only a `path` argument that a
    // patch does not have would let it write anywhere the rules allowed `write`.
    let patch_paths = if call.name == crate::runtime::tools::APPLY_PATCH_TOOL_NAME {
        let patch = call
            .input
            .get("input")
            .and_then(Value::as_str)
            .context("apply_patch requires the complete patch text in `input`")?;
        Some(crate::runtime::apply_patch::affected_paths(patch)?)
    } else if call.name == crate::runtime::tools::INTEGRATE_APPROVAL_NAME {
        // The host makes this call and lists every file it is about to change.
        Some(
            serde_json::from_value::<Vec<String>>(call.input["paths"].clone())
                .context("integrating a subagent's changes requires their `paths`")?,
        )
    } else {
        None
    };
    let patch_policy_paths = patch_paths
        .iter()
        .flatten()
        .map(|path| policy_path(root, permissions, path))
        .collect::<Vec<_>>();
    let workspace_path = if patch_paths.is_some() {
        None
    } else if matches!(
        call.name.as_str(),
        "read" | "write" | "edit" | "image_generate"
    ) {
        call.input["path"]
            .as_str()
            .and_then(|path| workspace_relative(root, permissions, path))
    } else {
        None
    };
    // Match workspace path rules against the same name for both spellings.
    // Keep the original call for execution and approval details.
    let policy_input = workspace_path.as_ref().map(|path| json!({"path": path}));
    let permission_call = if patch_paths.is_some() {
        PermissionCall::with_paths(&call.name, &call.input, &patch_policy_paths)
    } else {
        PermissionCall::new(&call.name, policy_input.as_ref().unwrap_or(&call.input))
    };
    let resolved_paths = patch_paths
        .iter()
        .flatten()
        .map(String::as_str)
        .chain(call.input["path"].as_str())
        .filter_map(|path| resolved_policy_path(root, permissions, path))
        .collect::<Vec<_>>();
    let mcp_origin = permissions.mcp_origins.get(&call.name);
    let permission_call = permission_call
        .with_resolved_paths(&resolved_paths)
        .with_mcp_origin(mcp_origin.as_ref());
    let mut boundary = if patch_paths.is_some() {
        patch_boundary(&call.id, &patch_policy_paths, permissions)
    } else {
        permission_boundary(call, permissions)
    };
    if patch_paths.is_none()
        && boundary == Boundary::OutsideSandbox
        && workspace_path
            .as_deref()
            .is_some_and(|path| !names_project_config(Path::new(path)))
    {
        boundary = Boundary::InsideSandbox;
    }
    if call.name == "workflow_directory"
        && boundary == Boundary::OutsideSandbox
        && call.input["path"].as_str().is_some_and(|path| {
            let simplified = dunce::simplified(Path::new(path));
            let simplified_root = dunce::simplified(root);
            !is_protected_path(simplified)
                && simplified
                    .strip_prefix(simplified_root)
                    .is_ok_and(|relative| {
                        relative.components().all(|component| {
                            matches!(
                                component,
                                std::path::Component::Normal(_) | std::path::Component::CurDir
                            )
                        }) && !names_project_config(relative)
                    })
        })
    {
        boundary = Boundary::InsideSandbox;
    }
    if boundary == Boundary::OutsideSandbox
        && let Some(checkout) = &permissions.host_task_checkout
        && classify_tool(&call.name, &call.input) == ToolCapability::FileWrite
    {
        let single_path = policy_path(
            root,
            permissions,
            call.input["path"].as_str().unwrap_or_default(),
        );
        let written: &[String] = if patch_paths.is_some() {
            &patch_policy_paths
        } else {
            std::slice::from_ref(&single_path)
        };
        if !written
            .iter()
            .all(|path| task_path_within_checkout(root, checkout, path))
        {
            bail!("Host task file writes must stay within the task workspace");
        }
        // File tools verify the canonical path against the checkout before writing.
        boundary = Boundary::InsideSandbox;
    }
    let decision = decide(&permission_call, &permissions.context(boundary));
    // An approval or denial has to name every file the patch would change.
    let decision = if patch_paths.as_ref().is_some_and(|paths| !paths.is_empty()) {
        Decision {
            reason: describe_patch_paths(&decision.reason, &patch_policy_paths),
            ..decision
        }
    } else {
        decision
    };
    if call.name == "bash" && decision.action == DecisionAction::Deny {
        if permissions.sandbox_refusal.as_deref() == Some(decision.reason.as_str()) {
            bail!("sandbox_unavailable: {}", decision.reason);
        }
        bail!("policy_denied: {}", decision.reason);
    }
    if scoped.is_some() {
        if boundary != Boundary::InsideSandbox
            || !permissions.effective_axes().approval.asks_for_approval()
        {
            bail!(
                "policy_denied: scoped permissions require an active sandbox and sandbox approvals"
            );
        }
        // Neither an exact session allow nor a trusted command prefix can
        // grant additional resources, even if the command itself is allowed.
        return Ok((
            boundary,
            Some(PendingAuthorization {
                once_only: true,
                scoped,
                permission_key: String::new(),
                reason:
                    "Grant the listed resources to this sandboxed command and its children once"
                        .to_owned(),
                prefix: None,
                review_boundary: None,
                patch_paths: Vec::new(),
            }),
        ));
    }
    match decision.action {
        DecisionAction::Allow => return Ok((boundary, None)),
        DecisionAction::Deny => bail!("{}", decision.reason),
        DecisionAction::Ask | DecisionAction::Review => {}
    }

    // A session grant skips the ordinary approval, but never an explicit ask
    // rule: rules are the user's standing policy for this exact call.
    let permission_key = session_permission_key(call, root, permissions, boundary);
    let mut prefix = None;
    let once_only = permissions.rules.ask_match(&permission_call).is_some();
    if !once_only {
        let scope = ExecApprovalScope::for_call(call, root, permissions, boundary);
        if session_allowed_tools.contains(&permission_key)
            || scope
                .as_ref()
                .is_some_and(|scope| scope.is_granted(session_allowed_tools))
        {
            return Ok((boundary, None));
        }
        prefix = scope.and_then(|scope| scope.proposed_grant(&call.input));
    }

    Ok((
        boundary,
        Some(PendingAuthorization {
            once_only,
            scoped: None,
            permission_key,
            reason: decision.reason,
            prefix,
            review_boundary: (decision.action == DecisionAction::Review).then_some(boundary),
            patch_paths: patch_policy_paths,
        }),
    ))
}

struct ProposedExecGrant {
    key: String,
    prefix: Vec<String>,
}

struct ExecApprovalScope<'a> {
    root: &'a Path,
    boundary: Boundary,
    permissions: &'a SessionPermissions,
    escalation: &'a str,
    desktop_session: Option<&'a str>,
    words: Vec<&'a str>,
}

impl<'a> ExecApprovalScope<'a> {
    fn for_call(
        call: &'a ToolCall,
        root: &'a Path,
        permissions: &'a SessionPermissions,
        boundary: Boundary,
    ) -> Option<Self> {
        if call.name != "bash" {
            return None;
        }
        let words =
            crate::runtime::permissions::literal_exec_words(call.input.get("command")?.as_str()?)?;
        Some(Self {
            root,
            boundary,
            permissions,
            escalation: sandbox_permissions(&call.input).unwrap_or("use_default"),
            desktop_session: bash_desktop_session_id(&call.input).ok()?,
            words,
        })
    }

    fn key(&self, prefix: &[&str]) -> String {
        grant_key(
            "exec-prefix",
            "bash",
            self.root,
            self.permissions,
            self.boundary,
            &(self.escalation, self.desktop_session, prefix),
        )
    }

    fn is_granted(&self, grants: &HashSet<String>) -> bool {
        (2..=self.words.len().min(8))
            .any(|length| grants.contains(&self.key(&self.words[..length])))
    }

    fn proposed_grant(&self, input: &Value) -> Option<ProposedExecGrant> {
        let prefix = input
            .get("prefixRule")?
            .as_array()?
            .iter()
            .map(Value::as_str)
            .collect::<Option<Vec<_>>>()?;
        if !(2..=8).contains(&prefix.len()) || !self.words.starts_with(&prefix) {
            return None;
        }
        Some(ProposedExecGrant {
            key: self.key(&prefix),
            prefix: prefix.into_iter().map(str::to_owned).collect(),
        })
    }
}

async fn request_permission(
    call: &ToolCall,
    interaction: Option<&InteractionClient>,
    pending: PendingAuthorization,
    session_allowed_tools: &mut HashSet<String>,
    cancellation: &CancellationToken,
) -> Result<()> {
    let PendingAuthorization {
        permission_key,
        reason,
        prefix,
        once_only,
        ..
    } = pending;
    let interaction = interaction.ok_or_else(|| {
        let category = if call.name == "bash" { "capability_unavailable: " } else { "" };
        anyhow::anyhow!(
            "{category}tool {:?} requires permission ({reason}), but no interaction frontend is connected",
            call.name
        )
    })?;
    let interaction = interaction.for_tool_call(&call.id);
    let permission_request = interaction.request(InteractionKind::Permission {
        tool_name: call.name.clone(),
        input: crate::runtime::browser_use::approval_input(call),
        reason: Some(reason),
        prefix_rule: prefix.as_ref().map(|grant| grant.prefix.clone()),
        once_only,
        requested_by: None,
        owner_only: false,
    });
    // Every permission prompt is cancellable. write/edit settle after
    // cancellation, so an uncancellable prompt would keep an aborted turn
    // waiting for an answer that can no longer be used.
    let response = tokio::select! {
        biased;
        _ = cancellation.cancelled() => bail!("Operation aborted"),
        response = permission_request => response,
    }
    .context("permission request failed; refusing to run the tool")?;

    match response {
        InteractionResponse::Permission(PermissionDecision::AllowOnce) => Ok(()),
        InteractionResponse::Permission(
            PermissionDecision::AllowScopedOnce
            | PermissionDecision::AllowTurn
            | PermissionDecision::AllowResourcesSession,
        ) => {
            bail!("ordinary permissions cannot consume a scoped grant")
        }
        InteractionResponse::Permission(PermissionDecision::AllowSession) => {
            session_allowed_tools.insert(permission_key);
            Ok(())
        }
        InteractionResponse::Permission(PermissionDecision::AllowPrefix) => {
            let grant = prefix.context("this approval did not offer a command prefix")?;
            session_allowed_tools.insert(grant.key);
            Ok(())
        }
        InteractionResponse::Permission(PermissionDecision::Deny) => {
            let category = if call.name == "bash" {
                "approval_denied: "
            } else {
                ""
            };
            bail!(
                "{category}user denied permission to run tool {:?}",
                call.name
            )
        }
        InteractionResponse::Answer(_) | InteractionResponse::Answers(_) => {
            Err(anyhow::Error::msg(format!(
                "permission request for tool {:?} received an answer",
                call.name
            )))
        }
        InteractionResponse::Plan(_) => Err(anyhow::Error::msg(format!(
            "permission request for tool {:?} received a plan decision",
            call.name
        ))),
        InteractionResponse::HostCoordination(_) => {
            bail!("permission request received a Host coordination response")
        }
    }
}

/// Report how much confinement the caller can enforce for this call.
///
/// The answer describes the confinement this call would leave, not a
/// sandboxed/unsandboxed property of the tool. Shell commands are confined by
/// the OS sandbox when it is running; file writes are confined to the
/// workspace; reads follow the sandbox's read view. MCP, subagent, and CodeMode
/// calls do not run inside the shell sandbox and have nothing to leave.
fn permission_boundary(call: &ToolCall, permissions: &SessionPermissions) -> Boundary {
    if let Some(path) = call.input.get("path").and_then(Value::as_str)
        && is_protected_path(Path::new(path))
    {
        return Boundary::ProtectedPath;
    }

    match classify_tool(&call.name, &call.input) {
        ToolCapability::ReadOnly | ToolCapability::State => Boundary::InsideSandbox,
        ToolCapability::Mcp | ToolCapability::Subagent | ToolCapability::Desktop => {
            Boundary::InsideSandbox
        }
        ToolCapability::FileWrite => match call.input.get("path").and_then(Value::as_str) {
            Some(path)
                if path_stays_in_workspace(Path::new(path))
                    && !names_project_config(Path::new(path)) =>
            {
                Boundary::InsideSandbox
            }
            _ => Boundary::OutsideSandbox,
        },
        ToolCapability::Shell => {
            if sandbox_permissions(&call.input) == Some("require_escalated") {
                return Boundary::OutsideSandbox;
            }
            if !permissions.sandbox_active {
                return Boundary::SandboxUnavailable;
            }
            if call.name == "write_stdin" {
                let session_id = call.input.get("sessionId").and_then(Value::as_str);
                let current_mode = permissions.effective_sandbox_mode();
                if let Some(record) =
                    session_id.and_then(|id| permissions.shell_session_confinement(id))
                {
                    if record.escalated || record.sandbox_mode.is_more_permissive_than(current_mode)
                    {
                        return Boundary::OutsideSandbox;
                    }
                } else {
                    return Boundary::OutsideSandbox;
                }
            }
            Boundary::InsideSandbox
        }
        ToolCapability::Other => Boundary::OutsideSandbox,
    }
}

/// The path a permission rule matches: workspace-relative when the path names
/// something inside the workspace, otherwise exactly what the caller wrote.
fn policy_path(root: &Path, permissions: &SessionPermissions, path: &str) -> String {
    workspace_relative(root, permissions, path).unwrap_or_else(|| path.to_owned())
}

/// The workspace-relative spelling of a path inside the workspace.
///
/// Absolute spellings get the same relative form so one rule selects both, and
/// an outside path keeps no relative form at all.
fn workspace_relative(root: &Path, permissions: &SessionPermissions, path: &str) -> Option<String> {
    workspace_relative_absolute_path(root, path)
        .or_else(|| {
            permissions
                .additional_workspace_roots
                .iter()
                .find_map(|root| workspace_relative_absolute_path(root, path))
        })
        .map(|relative| relative.to_string_lossy().into_owned())
}

/// The workspace-relative name under which deny and ask rules also match the
/// file at `path`, however the caller spelled it.
fn resolved_policy_path(
    root: &Path,
    permissions: &SessionPermissions,
    path: &str,
) -> Option<String> {
    std::iter::once(root)
        .chain(
            permissions
                .additional_workspace_roots
                .iter()
                .map(PathBuf::as_path),
        )
        .find_map(|workspace| resolved_workspace_path(root, workspace, path))
        .map(|name| name.to_string_lossy().into_owned())
}

/// Refuse the file `target`, to which the path `requested` turned out to lead,
/// when a deny or ask rule selects it.
///
/// An ask rule that selected `requested` as well is settled, because the user
/// allowed this call. For any other ask rule nobody was asked about `target`.
fn check_target_rules(
    tool: &str,
    root: &Path,
    permissions: &SessionPermissions,
    requested: &str,
    target: &str,
) -> Result<()> {
    let names = |path: &str| {
        std::iter::once(policy_path(root, permissions, path))
            .chain(resolved_policy_path(root, permissions, path))
            .collect::<Vec<_>>()
    };
    let (requested_names, target_names) = (names(requested), names(target));
    let input = Value::Null;
    let requested_call = PermissionCall::with_paths(tool, &input, &requested_names);
    let target_call = PermissionCall::with_paths(tool, &input, &target_names);
    if let Some(rule) = permissions.rules.deny_match(&target_call) {
        bail!("denied by permission rule {rule}: {requested} leads to {target}");
    }
    let unasked = permissions.rules.ask_rules().iter().find(|rule| {
        rule.matches(&target_call, RuleAction::Ask)
            && !rule.matches(&requested_call, RuleAction::Ask)
    });
    if let Some(rule) = unasked {
        bail!(
            "{requested} leads to {target}, for which permission rule {rule} requires approval. Name {target} itself to request it."
        );
    }
    Ok(())
}

/// The confinement a multi-file patch leaves: the strictest of its files.
///
/// Each path is judged exactly as a `write` to that path is judged, so a patch
/// that reaches outside the workspace, into project configuration, or at a
/// protected path cannot borrow the boundary of a file it also changes.
fn patch_boundary(call_id: &str, paths: &[String], permissions: &SessionPermissions) -> Boundary {
    paths
        .iter()
        .fold(Boundary::InsideSandbox, |strictest, path| {
            let call = crate::runtime::model::ToolCall {
                id: call_id.to_owned(),
                name: "write".to_owned(),
                input: json!({ "path": path }),
                arguments_error: None,
            };
            let boundary = permission_boundary(&call, permissions);
            if boundary_rank(boundary) > boundary_rank(strictest) {
                boundary
            } else {
                strictest
            }
        })
}

fn boundary_rank(boundary: Boundary) -> u8 {
    match boundary {
        Boundary::InsideSandbox => 0,
        Boundary::OutsideSandbox => 1,
        Boundary::SandboxUnavailable => 2,
        Boundary::ProtectedPath => 3,
    }
}

/// Name every file a patch would change in the approval or denial text.
fn describe_patch_paths(reason: &str, paths: &[String]) -> String {
    const MAX_LISTED: usize = 32;
    let mut text = format!("{reason} (patch files: ");
    for (index, path) in paths.iter().take(MAX_LISTED).enumerate() {
        if index > 0 {
            text.push_str(", ");
        }
        text.push_str(path);
    }
    if paths.len() > MAX_LISTED {
        use std::fmt::Write as _;
        let _ = write!(text, ", and {} more", paths.len() - MAX_LISTED);
    }
    text.push(')');
    text
}

/// A workspace-relative path with no `..` component stays inside the file
/// tools' confinement.
///
/// The file layer strips one leading `@` and expands `~` to the home
/// directory, so those forms are judged after the same normalization: a `~`
/// path segment names a path outside the workspace even though it is not
/// absolute. A bare `~` inside a longer file name (`~notes.txt`) stays a
/// workspace-relative file, matching [`crate::runtime::tool_fs`] path expansion.
///
/// Relative means every component is a name or `.`. On Windows a path can
/// leave the workspace without being absolute: `\Users\x` and `/tmp/x` have
/// a root and no drive, and `C:x` has a drive and no root. The file layer
/// joins the first to the workspace's drive root and resolves the second
/// against the process's folder on that drive, so both are outside.
fn path_stays_in_workspace(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let text = text.strip_prefix('@').unwrap_or(&text);
    if text == "~" || text.starts_with("~/") {
        return false;
    }
    #[cfg(windows)]
    if text.starts_with("~\\") {
        return false;
    }
    Path::new(text).components().all(|component| {
        matches!(
            component,
            std::path::Component::Normal(_) | std::path::Component::CurDir
        )
    })
}

/// Whether `path` lies in the project's `.vanora` folder. What is there
/// configures Vanora itself for this project (language servers, MCP servers,
/// agents, permission rules), so a write there needs the same approval as a
/// write outside the workspace, even though it stays inside it.
fn names_project_config(path: &Path) -> bool {
    let text = path.to_string_lossy();
    let text = text.strip_prefix('@').unwrap_or(&text);
    Path::new(text).components().any(|component| {
        matches!(component, std::path::Component::Normal(name)
            if crate::runtime::permissions::finds_folder(name, ".vanora"))
    })
}

impl AuthorizedCall {
    /// Whether policy lets this session `read` a path, judged like a call that
    /// the model makes next. A path that needs approval counts as readable.
    fn may_read(&self, path: &str, root: &Path) -> bool {
        self.file_permissions.as_deref().is_some_and(|permissions| {
            let call = ToolCall {
                id: self.call.id.clone(),
                name: "read".to_owned(),
                input: json!({"path": path}),
                arguments_error: None,
            };
            check_authorization(&call, root, permissions, &HashSet::new(), Origin::Agent).is_ok()
        })
    }

    /// `workspace` as this call may use it.
    ///
    /// The policy judged each path as the call spells it. A link, or another
    /// name that the system accepts for a file, can lead from there to a file
    /// that a deny or ask rule selects, which only shows once a tool resolved
    /// the path.
    pub(super) fn file_workspace(&self, root: &Path, workspace: &ToolWorkspace) -> ToolWorkspace {
        let mut workspace = workspace.clone();
        if let Some(permissions) = self
            .file_permissions
            .as_deref()
            .filter(|permissions| permissions.rules.guards_files())
        {
            let tool = self.call.name.clone();
            let root = root.to_owned();
            let permissions = permissions.clone();
            workspace.set_target_rules(Arc::new(move |requested: &str, target: &str| {
                check_target_rules(&tool, &root, &permissions, requested, target)
            }));
        }
        workspace
    }

    /// Report a failed file tool. A missing path comes with what exists around
    /// it, limited to the paths this session may read.
    pub(super) async fn file_error(
        &self,
        error: anyhow::Error,
        root: &Path,
        workspace: &ToolWorkspace,
    ) -> ToolResult {
        let hints = match error.downcast_ref::<PathNotFound>() {
            Some(PathNotFound(input)) => workspace
                .file_system
                .describe_missing(&workspace.root, input, &|path| self.may_read(path, root))
                .await
                .unwrap_or_default(),
            None => String::new(),
        };
        error_result(format!("tool error: {error:#}{hints}"))
    }
}

/// Refuse a file-tool target that policy protects after path resolution.
///
/// The policy sees only the request string, so an in-workspace symlink such as
/// `evil -> .git/config` passes the request check and resolves to a protected path.
/// File tools call this with their resolved target before touching the file.
pub(crate) fn ensure_target_not_protected(path: &crate::runtime::tool_fs::ToolPath) -> Result<()> {
    if is_protected_path(Path::new(path.as_str())) {
        bail!("path is protected by permission policy (.git)");
    }
    Ok(())
}

/// Refuse a resolved write/edit target that points into `.git`, `.env`, or
/// (when the call was authorized only as `InsideSandbox`) project `.vanora`
/// configuration.
pub(crate) fn ensure_write_target_not_protected(
    path: &crate::runtime::tool_fs::ToolPath,
    root: &Path,
    additional_roots: &[PathBuf],
    host_task_checkout: Option<&Path>,
    boundary: Boundary,
) -> Result<()> {
    ensure_target_not_protected(path)?;
    if boundary == Boundary::InsideSandbox
        && target_in_project_config(
            Path::new(path.as_str()),
            root,
            additional_roots,
            host_task_checkout,
        )
    {
        bail!(
            "path resolves into project configuration (.vanora) without outside-sandbox authorization"
        );
    }
    Ok(())
}

fn target_in_project_config(
    target: &Path,
    root: &Path,
    additional_roots: &[PathBuf],
    host_task_checkout: Option<&Path>,
) -> bool {
    let simplified_target = dunce::simplified(target);
    for base in std::iter::once(root)
        .chain(host_task_checkout)
        .chain(additional_roots.iter().map(PathBuf::as_path))
    {
        if let Ok(relative) = simplified_target.strip_prefix(dunce::simplified(base)) {
            return names_project_config(relative);
        }
        if let Ok(canonical_base) = base.canonicalize()
            && let Ok(relative) = simplified_target.strip_prefix(dunce::simplified(&canonical_base))
        {
            return names_project_config(relative);
        }
    }
    names_project_config(simplified_target)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A workspace-relative file write is classified as staying inside the
    /// sandbox; absolute paths and paths that climb out (`..`, `~`) are not.
    /// Windows-only spellings of the same escape are part of the predicate but
    /// are not exercised here.
    #[test]
    fn file_write_boundary_keeps_relative_paths_inside_the_workspace() {
        let permissions = crate::runtime::permissions::SessionPermissions::new(
            crate::runtime::legacy_permission_preset(crate::runtime::PermissionMode::Allow),
            crate::runtime::permissions::PermissionRules::empty(),
            false,
        );
        let call = |path: &str| crate::runtime::model::ToolCall {
            id: "call-boundary".to_owned(),
            name: "write".to_owned(),
            input: json!({"path": path}),
            arguments_error: None,
        };
        for path in ["notes/x.txt", "./src/lib.rs", "a/./b", "@notes.txt"] {
            assert_eq!(
                permission_boundary(&call(path), &permissions),
                Boundary::InsideSandbox,
                "{path}"
            );
        }
        for path in ["/tmp/outside.txt", "../x", "a/../../x", "@/tmp/x", "~/x"] {
            assert_eq!(
                permission_boundary(&call(path), &permissions),
                Boundary::OutsideSandbox,
                "{path}"
            );
        }
    }
}
