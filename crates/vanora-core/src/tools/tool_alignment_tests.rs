use std::fs;

use crate::{
    InteractionEvent,
    tool_command::{
        CommandConfinement, LocalToolCommandExecutor, ToolCommandFuture, ToolCommandOutput,
        ToolCommandRequest, ToolCommandSessionSnapshot, ToolCommandSessionStatus,
    },
};

use super::*;
use super::{
    bash::{BashTruncation, bash_timeout_status},
    grep::MAX_GREP_LINE_BYTES,
    write_stdin::format_process_snapshot,
};
use crate::permissions::{
    ApprovalPolicy, PermissionAxes, PermissionCall, PermissionPreset, ReviewFuture, SandboxMode,
};

fn tool_call(name: &str, input: Value) -> ToolCall {
    ToolCall {
        id: format!("call-{name}"),
        name: name.to_owned(),
        input,
        arguments_error: None,
    }
}

#[tokio::test]
async fn disabled_web_search_is_rejected_by_both_authorization_paths() {
    let mut permissions = SessionPermissions::new(
        PermissionPreset::FullAccess,
        PermissionRules::empty(),
        false,
    );
    permissions.web_search.set_enabled(false);
    let call = tool_call("web_search", json!({"query": "public docs"}));
    let root = Path::new(".");
    let mut grants = HashSet::new();
    assert!(matches!(
        authorize_without_wait(&call, root, &permissions, &grants),
        Err(error) if error.to_string() == "web_search is disabled"
    ));
    // Nested CodeMode calls go through this same gate.
    let outcome = authorize(
        &call,
        root,
        &mut permissions,
        None,
        &mut grants,
        &CancellationToken::new(),
        None,
    )
    .await;
    assert!(matches!(outcome, Err(error) if error.to_string() == "web_search is disabled"));
}

struct FixedReviewer(ReviewDecision);

impl AutoReviewer for FixedReviewer {
    fn review<'a>(&'a self, _request: &'a ReviewRequest) -> ReviewFuture<'a> {
        let decision = self.0;
        Box::pin(async move { decision })
    }
}

fn review_call() -> ToolCall {
    tool_call(
        "bash",
        json!({
            "command": "echo reviewed",
            "sandboxPermissions": "require_escalated",
            "justification": "test the automatic reviewer"
        }),
    )
}

fn review_permissions() -> SessionPermissions {
    SessionPermissions::new(
        PermissionPreset::ApproveForMe,
        PermissionRules::empty(),
        true,
    )
}

#[tokio::test]
async fn delegated_tasks_follow_the_host_command_policy() -> Result<()> {
    let rules = PermissionRules::from_value(&json!({
        "ask": ["Bash(echo reviewed:*)", "Write"]
    }))?;
    let mut permissions = SessionPermissions::from_axes(
        PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
        rules,
        true,
    );
    let directory = tempfile::tempdir()?;
    let checkout = directory.path().join("checkout");
    permissions.host_task_checkout = Some(checkout.clone());
    assert!(!permissions.tool_file_access().read_outside);
    assert!(!permissions.tool_file_access().write_outside);
    let mut allowed = HashSet::new();
    let cancellation = CancellationToken::new();
    for (call, sandbox_active, reason) in [
        (review_call(), true, "permission rule"),
        (
            tool_call("bash", json!({"command": "echo ready"})),
            false,
            "no sandbox is available",
        ),
    ] {
        permissions.sandbox_active = sandbox_active;
        let error = authorize(
            &call,
            &checkout,
            &mut permissions,
            None,
            &mut allowed,
            &cancellation,
            None,
        )
        .await
        .err()
        .context("command ran without approval")?;
        assert!(error.to_string().contains("requires permission"), "{error}");

        let (client, mut receiver) = InteractionClient::channel();
        let responder = tokio::spawn(async move {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("expected the host's command approval");
            };
            let InteractionKind::Permission { reason: actual, .. } = request.kind() else {
                panic!("expected a permission prompt");
            };
            assert!(
                actual
                    .as_ref()
                    .is_some_and(|actual| actual.contains(reason))
            );
            request.respond(InteractionResponse::Permission(
                PermissionDecision::AllowOnce,
            ))
        });
        let authorization = authorize(
            &call,
            &checkout,
            &mut permissions,
            Some(&client),
            &mut allowed,
            &cancellation,
            None,
        )
        .await;
        drop(client);
        responder.await??;
        authorization?;
    }

    let error = authorize(
        &tool_call(
            "write",
            json!({"path": "../original", "content": "outside"}),
        ),
        &checkout,
        &mut permissions,
        None,
        &mut allowed,
        &cancellation,
        None,
    )
    .await
    .err()
    .context("outside file write was authorized")?;
    assert!(
        error
            .to_string()
            .contains("must stay within the task workspace")
    );
    Ok(())
}

#[tokio::test]
async fn auto_review_allow_authorizes_without_a_prompt() {
    let mut permissions = review_permissions();
    let mut allowed = HashSet::new();
    let reviewer = FixedReviewer(ReviewDecision::Allow);
    let authorized = authorize(
        &review_call(),
        Path::new("."),
        &mut permissions,
        None,
        &mut allowed,
        &CancellationToken::new(),
        Some(&reviewer),
    )
    .await
    .expect("automatic review allowed the call");
    assert_eq!(authorized.call().name, "bash");
    assert!(allowed.is_empty());
}

#[tokio::test]
async fn auto_review_ask_falls_back_to_human_approval() {
    let mut permissions = review_permissions();
    let reviewer = FixedReviewer(ReviewDecision::Ask);
    let error = match authorize(
        &review_call(),
        Path::new("."),
        &mut permissions,
        None,
        &mut HashSet::new(),
        &CancellationToken::new(),
        Some(&reviewer),
    )
    .await
    {
        Ok(_) => panic!("an ask review must not run without a frontend"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("requires permission"));
}

#[tokio::test]
async fn auto_review_deny_blocks_without_a_prompt() {
    let mut permissions = review_permissions();
    let reviewer = FixedReviewer(ReviewDecision::Deny);
    let error = match authorize(
        &review_call(),
        Path::new("."),
        &mut permissions,
        None,
        &mut HashSet::new(),
        &CancellationToken::new(),
        Some(&reviewer),
    )
    .await
    {
        Ok(_) => panic!("a denied review must not run"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("automatic review denied"));
}

#[tokio::test]
async fn review_without_a_reviewer_falls_back_to_human_approval() {
    let mut permissions = review_permissions();
    let error = match authorize(
        &review_call(),
        Path::new("."),
        &mut permissions,
        None,
        &mut HashSet::new(),
        &CancellationToken::new(),
        None,
    )
    .await
    {
        Ok(_) => panic!("a review without a reviewer must not run without a frontend"),
        Err(error) => error,
    };
    assert!(error.to_string().contains("requires permission"));
}

/// A path leaves the workspace unless every component is a name or `.`.
/// On Windows that includes paths that are not absolute: rooted ones
/// without a drive and drive-relative ones.
#[test]
fn only_purely_relative_file_paths_stay_in_the_workspace() {
    for path in ["notes/x.txt", "./src/lib.rs", "a/./b", "@notes.txt"] {
        assert!(path_stays_in_workspace(Path::new(path)), "{path}");
    }
    let mut outside = vec!["/tmp/outside.txt", "../x", "a/../../x", "@/tmp/x", "~/x"];
    if cfg!(windows) {
        outside.extend([
            r"\Users\me\.ssh\config",
            r"C:\Windows\x",
            "C:x",
            r"C:..\x",
            r"\\server\share\x",
            r"\\?\C:\x",
            r"~\x",
        ]);
    }
    for path in outside {
        assert!(!path_stays_in_workspace(Path::new(path)), "{path}");
    }
}

#[tokio::test]
async fn absolute_workspace_writes_and_edits_run_without_approval() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let workspace = ToolWorkspace::local(&root)?;
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let mcp = McpClientManager::empty(root.clone());
    let cancellation = CancellationToken::new();
    let permissions = SessionPermissions::new(
        PermissionPreset::AskForApproval,
        PermissionRules::empty(),
        false,
    );
    let target = root.join("new").join("notes.txt");
    for call in [
        tool_call("write", json!({"path": target, "content": "before\n"})),
        tool_call(
            "edit",
            json!({"path": target, "edits": [{"oldText": "before", "newText": "after"}]}),
        ),
    ] {
        let authorized = authorize_without_wait(&call, &root, &permissions, &HashSet::new())?
            .context("workspace file operation unexpectedly needs approval")?;
        let result = execute_parallel_tool(
            authorized,
            &root,
            &workspace,
            &executor,
            None,
            None,
            &mcp,
            &cancellation,
            None,
            &mut |_| Ok(()),
        )
        .await;
        assert!(!result.is_error, "{}: {}", call.name, result.content);
    }
    assert_eq!(fs::read_to_string(target)?, "after\n");
    Ok(())
}

#[test]
fn absolute_workspace_writes_and_edits_keep_path_rules() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let base = directory.path().canonicalize()?;
    let root = base.join("workspace");
    let rules = PermissionRules::from_value(&json!({
        "ask": ["Write(notes.txt)", "Edit(notes.txt)"],
        "deny": ["Write(private/**)", "Edit(private/**)"]
    }))?;
    let permissions = SessionPermissions::new(PermissionPreset::AskForApproval, rules, true);
    let grants = HashSet::new();
    for name in ["write", "edit"] {
        for path in [
            root.join("notes.txt"),
            root.join(".vanora/lsp.json"),
            root.join("nested/../../outside.txt"),
            base.join("workspace-other/notes.txt"),
        ] {
            let call = tool_call(name, json!({"path": path}));
            assert!(
                authorize_without_wait(&call, &root, &permissions, &grants)?.is_none(),
                "{name} {path:?} should require approval"
            );
        }
        for path in [root.join("private/notes.txt"), root.join(".env")] {
            let call = tool_call(name, json!({"path": path}));
            assert!(
                authorize_without_wait(&call, &root, &permissions, &grants).is_err(),
                "{name} {path:?} should be denied"
            );
        }
    }
    Ok(())
}

#[test]
fn writes_to_project_configuration_need_approval() {
    let permissions = SessionPermissions::from_axes(
        PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
        PermissionRules::empty(),
        true,
    );
    for path in [
        ".vanora/lsp.json",
        "@.vanora/mcp.json",
        "sub/.VANORA/agents/x.md",
    ] {
        let call = tool_call("write", json!({ "path": path }));
        assert_eq!(
            permission_boundary(&call, &permissions),
            Boundary::OutsideSandbox,
            "{path} configures Vanora for the project"
        );
    }
    assert_eq!(
        permission_boundary(
            &tool_call("write", json!({ "path": "docs/vanora.md" })),
            &permissions
        ),
        Boundary::InsideSandbox
    );
}

#[tokio::test]
async fn tilde_prefixed_writes_report_an_outside_boundary() {
    let mut permissions = SessionPermissions::from_axes(
        PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
        PermissionRules::empty(),
        true,
    );
    for path in ["~/x", "@~/x"] {
        let call = tool_call("write", json!({ "path": path }));
        let boundary = permission_boundary(&call, &permissions);
        assert_eq!(
            boundary,
            Boundary::OutsideSandbox,
            "{path} expands to the home directory, so it leaves the workspace"
        );
        assert_eq!(
            decide(
                &PermissionCall::new(&call.name, &call.input),
                &permissions.context(boundary)
            )
            .action,
            DecisionAction::Ask,
            "{path} leaves the workspace, so on-request must ask before writing"
        );
    }
    assert_eq!(
        permission_boundary(
            &tool_call("write", json!({ "path": "notes/x.txt" })),
            &permissions
        ),
        Boundary::InsideSandbox,
        "a workspace-relative path stays inside"
    );
    assert_eq!(
        permission_boundary(
            &tool_call("write", json!({ "path": "~notes.txt" })),
            &permissions
        ),
        Boundary::InsideSandbox,
        "a `~` inside a file name is a workspace-relative file, matching the file layer"
    );
    let protected = tool_call("write", json!({ "path": "@.env", "content": "x" }));
    assert_eq!(
        permission_boundary(&protected, &permissions),
        Boundary::ProtectedPath,
        "the file layer strips one leading `@`, so `@.env` is the protected `.env`"
    );
    assert_eq!(
        decide(
            &PermissionCall::new(&protected.name, &protected.input),
            &permissions.context(Boundary::ProtectedPath)
        )
        .action,
        DecisionAction::Deny
    );

    permissions.set_axes(PermissionAxes::new(
        SandboxMode::WorkspaceWrite,
        ApprovalPolicy::Never,
    ));
    let never_call = tool_call("write", json!({ "path": "@~/x", "content": "x" }));
    assert_eq!(
        decide(
            &PermissionCall::new(&never_call.name, &never_call.input),
            &permissions.context(permission_boundary(&never_call, &permissions))
        )
        .action,
        DecisionAction::Deny,
        "`never` denies a write that leaves the workspace"
    );
    let error = match authorize(
        &tool_call("write", json!({ "path": "@~/x", "content": "x" })),
        Path::new("."),
        &mut permissions,
        None,
        &mut HashSet::new(),
        &CancellationToken::new(),
        None,
    )
    .await
    {
        Ok(_) => panic!("`never` must refuse a write that leaves the workspace"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("the approval policy is `never`"),
        "{error}"
    );
}

#[tokio::test]
async fn approved_outside_file_access_reaches_the_file_layer() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let base = directory.path().canonicalize()?;
    let root = base.join("workspace");
    fs::create_dir(&root)?;
    let existing = base.join("existing.txt");
    fs::write(&existing, "before\n")?;
    let created = base.join("created.txt");
    let workspace = ToolWorkspace::local(&root)?;
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());

    workspace.set_file_access(true, true);
    write_file(
        &json!({ "path": existing, "content": "after\n" }),
        &workspace,
        &cancellation,
    )
    .await?;
    assert_eq!(fs::read_to_string(&existing)?, "after\n");
    write_file(
        &json!({ "path": created, "content": "created\n" }),
        &workspace,
        &cancellation,
    )
    .await?;
    assert_eq!(fs::read_to_string(&created)?, "created\n");
    edit_file(
        &json!({
            "path": existing,
            "edits": [{ "oldText": "after", "newText": "edited" }],
        }),
        "call-edit-outside",
        &workspace,
        &cancellation,
        &mut emit,
    )
    .await?;
    assert_eq!(fs::read_to_string(&existing)?, "edited\n");

    workspace.set_file_access(false, false);
    assert!(
        write_file(
            &json!({ "path": existing, "content": "denied\n" }),
            &workspace,
            &cancellation,
        )
        .await
        .is_err()
    );
    assert!(
        edit_file(
            &json!({
                "path": existing,
                "edits": [{ "oldText": "edited", "newText": "denied" }],
            }),
            "call-edit-outside-denied",
            &workspace,
            &cancellation,
            &mut emit,
        )
        .await
        .is_err()
    );
    assert_eq!(fs::read_to_string(&existing)?, "edited\n");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_edit_targets_cannot_escape_the_workspace() -> Result<()> {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir()?;
    let base = directory.path().canonicalize()?;
    let root = base.join("workspace");
    let outside = base.join("outside");
    fs::create_dir(&root)?;
    fs::create_dir(&outside)?;
    fs::write(root.join("notes.txt"), "inside\n")?;
    fs::write(outside.join("existing.txt"), "outside\n")?;
    symlink(&outside, root.join("link"))?;

    let workspace = ToolWorkspace::local(&root)?;
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    workspace.set_file_access(true, true);

    edit_file(
        &json!({
            "path": "notes.txt",
            "edits": [{ "oldText": "inside", "newText": "edited" }],
        }),
        "call-edit-inside",
        &workspace,
        &cancellation,
        &mut emit,
    )
    .await?;
    assert_eq!(fs::read_to_string(root.join("notes.txt"))?, "edited\n");

    let error = edit_file(
        &json!({
            "path": "link/existing.txt",
            "edits": [{ "oldText": "outside", "newText": "escaped" }],
        }),
        "call-edit-symlink",
        &workspace,
        &cancellation,
        &mut emit,
    )
    .await
    .err()
    .expect("a symlinked edit target must not resolve outside the workspace");
    assert!(
        error
            .to_string()
            .contains("path escapes the working directory"),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(outside.join("existing.txt"))?,
        "outside\n"
    );

    // The same containment through the public write path, not only the
    // resolver: a new file and an existing one under the symlinked parent.
    for path in ["link/new.txt", "link/existing.txt"] {
        let error = write_file(
            &json!({ "path": path, "content": "escaped" }),
            &workspace,
            &cancellation,
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("{path} must not write through the symlink"));
        assert!(
            error
                .to_string()
                .contains("path escapes the working directory"),
            "{path}: {error}"
        );
    }
    assert!(!outside.join("new.txt").exists());
    assert_eq!(
        fs::read_to_string(outside.join("existing.txt"))?,
        "outside\n"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn symlinked_targets_cannot_reach_protected_paths() -> Result<()> {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?.join("workspace");
    fs::create_dir(&root)?;
    fs::write(root.join(".env"), "SECRET=1\n")?;
    fs::write(root.join("notes.txt"), "inside\n")?;
    symlink(".env", root.join("evil"))?;
    symlink("notes.txt", root.join("good"))?;

    let workspace = ToolWorkspace::local(&root)?;
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    // Full access is the strictest bypass attempt: protected paths stay
    // denied whatever the axes allow.
    workspace.set_file_access(true, true);

    let protected = "path is protected by permission policy";
    let Err(error) = read_file(&json!({ "path": "evil" }), &workspace, None, &cancellation).await
    else {
        panic!("reading through a symlink to .env must be refused");
    };
    assert!(error.to_string().contains(protected), "{error}");
    let Err(error) = write_file(
        &json!({ "path": "evil", "content": "overwritten\n" }),
        &workspace,
        &cancellation,
    )
    .await
    else {
        panic!("writing through a symlink to .env must be refused");
    };
    assert!(error.to_string().contains(protected), "{error}");
    let Err(error) = edit_file(
        &json!({
            "path": "evil",
            "edits": [{ "oldText": "SECRET", "newText": "public" }],
        }),
        "call-edit-protected-symlink",
        &workspace,
        &cancellation,
        &mut emit,
    )
    .await
    else {
        panic!("editing through a symlink to .env must be refused");
    };
    assert!(error.to_string().contains(protected), "{error}");
    assert_eq!(fs::read_to_string(root.join(".env"))?, "SECRET=1\n");

    // The protected path itself is refused, not only the symlinked alias.
    let Err(error) = read_file(&json!({ "path": ".env" }), &workspace, None, &cancellation).await
    else {
        panic!("reading .env must be refused");
    };
    assert!(error.to_string().contains(protected), "{error}");
    let Err(error) = write_file(
        &json!({ "path": ".env", "content": "overwritten\n" }),
        &workspace,
        &cancellation,
    )
    .await
    else {
        panic!("writing .env must be refused");
    };
    assert!(error.to_string().contains(protected), "{error}");
    let Err(error) = edit_file(
        &json!({
            "path": ".env",
            "edits": [{ "oldText": "SECRET", "newText": "public" }],
        }),
        "call-edit-protected-env",
        &workspace,
        &cancellation,
        &mut emit,
    )
    .await
    else {
        panic!("editing .env must be refused");
    };
    assert!(error.to_string().contains(protected), "{error}");
    assert_eq!(fs::read_to_string(root.join(".env"))?, "SECRET=1\n");

    // A symlink to an unprotected workspace file still works.
    let read = read_file(&json!({ "path": "good" }), &workspace, None, &cancellation).await?;
    assert_eq!(read.content, "inside\n");
    write_file(
        &json!({ "path": "good", "content": "through symlink\n" }),
        &workspace,
        &cancellation,
    )
    .await?;
    assert_eq!(
        fs::read_to_string(root.join("notes.txt"))?,
        "through symlink\n"
    );
    edit_file(
        &json!({
            "path": "good",
            "edits": [{ "oldText": "symlink", "newText": "link" }],
        }),
        "call-edit-good-symlink",
        &workspace,
        &cancellation,
        &mut emit,
    )
    .await?;
    assert_eq!(
        fs::read_to_string(root.join("notes.txt"))?,
        "through link\n"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn searches_skip_protected_targets_reached_through_symlinks() -> Result<()> {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?.join("workspace");
    fs::create_dir(&root)?;
    fs::create_dir(root.join(".git"))?;
    fs::create_dir(root.join("dir"))?;
    fs::write(root.join(".env"), "SECRET=1\n")?;
    fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n")?;
    fs::write(root.join("notes.txt"), "visible needle\n")?;
    fs::write(root.join("dir/.env"), "SECRET=2\n")?;
    symlink(".env", root.join("evil"))?;
    symlink(".git", root.join("gitsym"))?;
    symlink("dir", root.join("dirlink"))?;

    let workspace = ToolWorkspace::local(&root)?;
    let cancellation = CancellationToken::new();
    // Full access is the strictest bypass attempt: protected paths stay
    // denied whatever the axes allow.
    workspace.set_file_access(true, true);

    // The pattern matches both protected files, so any leak shows up.
    for path in ["evil", "dirlink", "gitsym", "gitsym/HEAD"] {
        let (content, _) = grep_files(
            &json!({ "pattern": "SECRET|refs", "path": path }),
            &workspace,
            &cancellation,
        )
        .await?;
        assert_eq!(content, "No matches found", "grep({path}) read a target");
    }
    // An ordinary directory search still works and still skips the
    // protected files it walks past.
    let (content, _) = grep_files(
        &json!({ "pattern": "SECRET|needle", "path": "." }),
        &workspace,
        &cancellation,
    )
    .await?;
    assert!(content.contains("notes.txt:1: visible needle"), "{content}");
    assert!(!content.contains("SECRET"), "{content}");

    // Reading the file tools agree: the same aliases are denied.
    let protected = "path is protected by permission policy";
    let mut emit = |_event: AgentEvent| Ok(());
    for path in ["evil", "gitsym/HEAD"] {
        let Err(error) = read_file(&json!({ "path": path }), &workspace, None, &cancellation).await
        else {
            panic!("reading {path} must be refused");
        };
        assert!(error.to_string().contains(protected), "{path}: {error}");
        let Err(error) = write_file(
            &json!({ "path": path, "content": "overwritten\n" }),
            &workspace,
            &cancellation,
        )
        .await
        else {
            panic!("writing {path} must be refused");
        };
        assert!(error.to_string().contains(protected), "{path}: {error}");
        let Err(error) = edit_file(
            &json!({
                "path": path,
                "edits": [{ "oldText": "refs", "newText": "overwritten" }],
            }),
            "call-edit-protected-alias",
            &workspace,
            &cancellation,
            &mut emit,
        )
        .await
        else {
            panic!("editing {path} must be refused");
        };
        assert!(error.to_string().contains(protected), "{path}: {error}");
    }
    assert_eq!(fs::read_to_string(root.join(".env"))?, "SECRET=1\n");
    assert_eq!(
        fs::read_to_string(root.join(".git/HEAD"))?,
        "ref: refs/heads/main\n"
    );
    Ok(())
}

#[test]
fn lsp_tools_are_registered_read_only_and_parallel_safe() {
    let specs = definitions();
    for name in ["lsp", "lsp_diagnostics"] {
        let spec = specs
            .iter()
            .find(|spec| spec.name == name)
            .unwrap_or_else(|| panic!("{name} is not registered"));
        assert_eq!(spec.execution_mode, None);
        assert!(!is_side_effecting(&tool_call(name, json!({}))));
        assert!(is_stateless_tool(name));
    }
}

#[cfg(unix)]
fn process_session_id(content: &str) -> String {
    content
        .split_once("session ID ")
        .expect("process output names its session")
        .1
        .split_whitespace()
        .next()
        .expect("the session id is not empty")
        .to_owned()
}

#[tokio::test]
async fn bash_drains_output_after_exit_before_finalizing() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let executor = LocalToolCommandExecutor::default();
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    let result = run_shell(
        &json!({
            "command": "i=0; while [ $i -lt 3000 ]; do printf 'line-%04d-xxxxxxxxxxxxxxxx\\n' $i; i=$((i+1)); done; printf 'FINAL-TAIL-SENTINEL\\n'",
            "yieldMs": 10000
        }),
        &root,
        &executor,
        None,
        &cancellation,
        "call-bash-tail",
        &mut emit,
    )
    .await?;
    assert!(
        result.content.contains("FINAL-TAIL-SENTINEL"),
        "missing final tail: {}",
        result.content
    );
    let full_output_path = result
        .details
        .as_ref()
        .and_then(|details| details["truncation"]["fullOutput"]["path"].as_str())
        .context("expected a full-output file for truncated bash output")?;
    let full_output = fs::read_to_string(full_output_path)?;
    assert!(
        full_output.contains("FINAL-TAIL-SENTINEL"),
        "full output did not contain the final tail"
    );
    let _ = fs::remove_file(full_output_path);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn bash_handoff_keeps_a_split_utf8_sequence() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let executor = LocalToolCommandExecutor::default();
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    let start = run_shell(
        &json!({
            "command": "printf '\\342'; sleep 0.4; printf '\\202\\254'",
            "yieldMs": 250
        }),
        &root,
        &executor,
        None,
        &cancellation,
        "call-bash-utf8",
        &mut emit,
    )
    .await?;
    let session_id = process_session_id(&start.content);
    let mut output = start.content;
    for _ in 0..5 {
        let read = run_write_stdin(
            &json!({"sessionId": session_id, "yieldMs": 250}),
            &executor,
            &cancellation,
            "call-process-utf8",
            &mut emit,
        )
        .await?;
        output.push_str(&read.content);
        if output.contains('€') {
            break;
        }
    }
    assert!(output.contains('€'), "decoded output was {output:?}");
    assert!(
        !output.contains('\u{fffd}'),
        "decoded output was {output:?}"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn process_exit_notification_preserves_buffered_output() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let queue = AgentQueueHandle::new_detached();
    queue.enable_background_input();
    let executor = LocalToolCommandExecutor::default();
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    let mut start = run_shell(
        &json!({
            "command": "while [ ! -f ready ]; do sleep 0.05; done; printf 'kept output'; exit 7",
            "yieldMs": 250
        }),
        &root,
        &executor,
        None,
        &cancellation,
        "process-start",
        &mut emit,
    )
    .await?;
    register_process_completion(&mut start, &executor, Some(&queue)).await;
    assert!(start.content.contains(BACKGROUND_COMPLETION_GUIDANCE));
    let details = start.details.unwrap();
    assert_eq!(details["completionNotification"], true);
    let id = details["sessionId"].as_str().unwrap();
    let snapshots = executor.background_processes();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].session_id, id);
    assert!(snapshots[0].is_running());

    std::fs::write(root.join("ready"), [])?;
    let event = tokio::time::timeout(Duration::from_secs(3), queue.next_background_input()).await?;
    let message = event
        .into_model_input()
        .into_message_with_class(None)
        .pi_event_value(0)?;
    assert_eq!(message["role"], "custom");
    assert_eq!(message["customType"], crate::RUNTIME_NOTIFICATION_TYPE);
    let event = message["content"].as_str().context("completion text")?;
    assert!(
        event.contains(id) && event.contains("\"exitCode\":7"),
        "{event}"
    );
    // Inspecting background snapshots does not drain the buffered output for write_stdin.
    let snapshots = executor.background_processes();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].exit_code, Some(7));
    assert!(snapshots[0].is_failed());
    assert!(
        snapshots[0].output_preview.contains("kept output"),
        "{:?}",
        snapshots[0].output_preview
    );

    let read = run_write_stdin(
        &json!({"sessionId": id}),
        &executor,
        &cancellation,
        "process-read",
        &mut emit,
    )
    .await?;
    assert!(read.content.contains("kept output"), "{}", read.content);
    assert!(
        read.is_error,
        "non-zero exit from background process should mark write_stdin as error"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn process_results_carry_the_session_state_as_fields() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let executor = LocalToolCommandExecutor::default();
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    let quick = run_shell(
        &json!({
            "command": "printf 'quick done'",
            "desktopSessionId": null,
            "timeout": null,
            "yieldMs": null,
            "tty": null,
        }),
        &root,
        &executor,
        None,
        &cancellation,
        "call-null-fields",
        &mut emit,
    )
    .await?;
    assert!(!quick.is_error);
    assert!(
        executor.background_processes().is_empty(),
        "foreground completion must not linger in background_processes"
    );

    let start = run_shell(
        &json!({
            "command": "IFS= read -r line; printf 'received: %s' \"$line\"; sleep 5",
            "desktopSessionId": null,
            "timeout": null,
            "yieldMs": 250,
            "tty": null,
        }),
        &root,
        &executor,
        None,
        &cancellation,
        "call-process-fields",
        &mut emit,
    )
    .await?;
    let details = start.details.expect("process results carry details");
    assert_eq!(details["status"], json!("running"));
    assert_eq!(details["exitCode"], Value::Null);
    let session_id = details["sessionId"]
        .as_str()
        .expect("running results name their session")
        .to_owned();

    let received = run_write_stdin(
        &json!({"sessionId": session_id, "chars": "fixture input\n", "yieldMs": 250}),
        &executor,
        &cancellation,
        "write-test-input",
        &mut emit,
    )
    .await?;
    assert!(
        received.content.contains("received: fixture input"),
        "{}",
        received.content
    );
    assert!(!received.is_error);

    let ended = run_write_stdin(
        &json!({"terminate": true, "sessionId": session_id}),
        &executor,
        &cancellation,
        "call-process-fields-end",
        &mut emit,
    )
    .await?;
    assert!(
        !ended.is_error,
        "explicit termination via write_stdin must not be marked is_error"
    );
    let details = ended.details.expect("process results carry details");
    assert_eq!(details["status"], json!("exited"));
    assert!(details["exitCode"].is_number(), "{}", details);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn bash_honors_multi_second_yield_and_stop_background_session() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let executor = LocalToolCommandExecutor::default();
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());

    // A command finishing in ~1.2s completes inline instead of prematurely backgrounding at 1s.
    let inline = run_shell(
        &json!({"command": "sleep 1.2; printf 'completed-inline'"}),
        &root,
        &executor,
        None,
        &cancellation,
        "call-inline-over-1s",
        &mut emit,
    )
    .await?;
    assert!(!inline.is_error);
    assert!(
        inline.content.contains("completed-inline"),
        "{}",
        inline.content
    );
    assert!(inline.details.is_none());
    assert!(executor.background_processes().is_empty());

    // A backgrounded session can be stopped via stop_background_session.
    let bg = run_shell(
        &json!({"command": "printf 'started\\n'; sleep 30", "yieldMs": 250}),
        &root,
        &executor,
        None,
        &cancellation,
        "call-stop-bg",
        &mut emit,
    )
    .await?;
    let id = bg.details.unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(executor.stop_background_session(&id)?);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let snapshots = executor.background_processes();
        if snapshots.first().is_some_and(|proc| !proc.is_running()) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "background process did not settle after stop_background_session"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!executor.stop_background_session(&id)?);
    Ok(())
}

#[test]
fn a_local_executor_only_keeps_sessions_while_unconfined() {
    let executor = LocalToolCommandExecutor::default();
    assert!(executor.set_sandbox_mode(crate::SandboxMode::DangerFullAccess));
    assert!(!executor.set_sandbox_mode(crate::SandboxMode::ReadOnly));
}

#[cfg(unix)]
#[tokio::test]
async fn command_start_and_output_poll_use_bounded_waits() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let executor = LocalToolCommandExecutor::default();
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    let error = run_shell(
        &json!({"command": "true", "yieldMs": 100}),
        &root,
        &executor,
        None,
        &cancellation,
        "call-process-short-start-wait",
        &mut emit,
    )
    .await
    .err()
    .expect("start rejects a wait below its 250 ms floor");
    assert!(
        error.to_string().contains("250 to 30000"),
        "unexpected error: {error:#}"
    );

    let start = run_shell(
        &json!({"command": "sleep 5", "yieldMs": 250}),
        &root,
        &executor,
        None,
        &cancellation,
        "call-process-long-read-wait",
        &mut emit,
    )
    .await?;
    let session_id = process_session_id(&start.content);
    let started = std::time::Instant::now();
    run_write_stdin(
        &json!({"sessionId": session_id, "yieldMs": 250}),
        &executor,
        &cancellation,
        "call-process-short-read",
        &mut emit,
    )
    .await?;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "a short read waited {:?}",
        started.elapsed()
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn write_stdin_reads_keep_a_split_utf8_sequence() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let executor = LocalToolCommandExecutor::default();
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    let start = run_shell(
        &json!({
            "command": "printf '\\342'; sleep 0.4; printf '\\202\\254'; sleep 0.2",
            "yieldMs": 250
        }),
        &root,
        &executor,
        None,
        &cancellation,
        "call-process-split-start",
        &mut emit,
    )
    .await?;
    let session_id = process_session_id(&start.content);
    let mut output = start.content;
    for _ in 0..5 {
        let read = run_write_stdin(
            &json!({"sessionId": session_id, "yieldMs": 250}),
            &executor,
            &cancellation,
            "call-process-split-read",
            &mut emit,
        )
        .await?;
        output.push_str(&read.content);
        if output.contains('€') {
            break;
        }
    }
    assert!(output.contains('€'), "decoded output was {output:?}");
    assert!(
        !output.contains('\u{fffd}'),
        "decoded output was {output:?}"
    );
    Ok(())
}

#[tokio::test]
async fn grep_skips_an_overlong_line_and_continues() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut contents = vec![b'a'; MAX_GREP_LINE_BYTES + 10];
    contents.push(b'\n');
    contents.extend_from_slice(b"needle\n");
    fs::write(directory.path().join("large.txt"), contents)?;
    let workspace = ToolWorkspace::local(directory.path())?;
    let (content, details) = grep_files(
        &json!({"pattern": "needle", "path": "large.txt"}),
        &workspace,
        &CancellationToken::new(),
    )
    .await?;
    assert!(content.contains("needle"), "grep output was {content:?}");
    assert!(
        content.contains("scan limit and were skipped"),
        "grep output was {content:?}"
    );
    assert_eq!(
        details
            .as_ref()
            .and_then(|details| details["linesSkipped"].as_u64()),
        Some(1)
    );
    Ok(())
}

#[tokio::test]
async fn find_limit_notice_matches_pi() -> Result<()> {
    let directory = tempfile::tempdir()?;
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(directory.path().join(name), "x")?;
    }
    let workspace = ToolWorkspace::local(directory.path())?;
    let content = find_files(
        &json!({"pattern": "*.txt", "limit": 1}),
        &workspace,
        &CancellationToken::new(),
    )
    .await?;
    assert!(
        content.contains("[1 results limit reached]"),
        "find output was {content:?}"
    );
    assert!(
        !content.contains("Use limit="),
        "find output was {content:?}"
    );
    Ok(())
}

#[tokio::test]
async fn ls_not_a_directory_error_uses_the_resolved_path() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("file.txt");
    fs::write(&file, "x")?;
    let file = file.canonicalize()?;
    let workspace = ToolWorkspace::local(directory.path())?;
    let error = match list_directory(
        &json!({"path": "file.txt"}),
        &workspace,
        &CancellationToken::new(),
    )
    .await
    {
        Ok(_) => panic!("expected a Not a directory error"),
        Err(error) => error,
    };
    assert_eq!(
        error.to_string(),
        format!("Not a directory: {}", file.display())
    );
    Ok(())
}

#[tokio::test]
async fn single_edit_no_change_matches_pi_message() -> Result<()> {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("file.txt"), "hello\n")?;
    let workspace = ToolWorkspace::local(directory.path())?;
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    let error = match edit_file(
        &json!({"path": "file.txt", "oldText": "hello", "newText": "hello"}),
        "call-edit",
        &workspace,
        &cancellation,
        &mut emit,
    )
    .await
    {
        Ok(_) => panic!("expected a no-change error"),
        Err(error) => error,
    };
    assert_eq!(
        error.to_string(),
        "No changes made to file.txt. The replacement produced identical content. This might indicate an issue with special characters or the text not existing as expected."
    );
    Ok(())
}

#[test]
fn bash_truncation_notice_is_single_inline_block() {
    let truncation = BashTruncation {
        truncated: true,
        truncated_by_lines: true,
        total_lines: 10,
        output_lines: 3,
        total_bytes: 1000,
        output_bytes: 300,
        last_line_partial: false,
        last_line_bytes: 0,
    };
    assert_eq!(
        truncation.notice(Some("/tmp/full.log")),
        Some("[Showing lines 8-10 of 10. Full output: /tmp/full.log]".to_owned())
    );
}

#[test]
fn bash_timeout_status_uses_the_configured_timeout() {
    assert_eq!(
        bash_timeout_status(Some(Duration::from_millis(500))),
        "Command timed out after 0.5 seconds"
    );
    assert_eq!(bash_timeout_status(None), "Command timed out");
}

#[test]
fn running_timed_out_process_mentions_its_timeout() {
    let (content, _, _) = format_process_snapshot(ToolCommandSessionSnapshot {
        id: "cmd-1".to_owned(),
        stdout: Vec::new(),
        stderr: Vec::new(),
        combined_output: Some(b"output".to_vec()),
        combined_output_text: Some("output".to_owned()),
        stdout_truncated_bytes: 0,
        stderr_truncated_bytes: 0,
        status: ToolCommandSessionStatus::Running,
        timed_out: true,
    });
    assert!(
        content.contains("reached its timeout and is being terminated"),
        "process output was {content:?}"
    );
}

fn test_permissions(mode: PermissionMode) -> SessionPermissions {
    SessionPermissions::from_axes(
        crate::legacy_permission_preset(mode).axes(),
        PermissionRules::empty(),
        false,
    )
}

struct TestConfinement(CommandConfinement);

impl ToolCommandExecutor for TestConfinement {
    fn confinement(&self) -> CommandConfinement {
        self.0
    }

    fn execute<'a>(
        &'a self,
        _request: ToolCommandRequest,
    ) -> ToolCommandFuture<'a, ToolCommandOutput> {
        Box::pin(async { anyhow::bail!("test executor does not run commands") })
    }
}

#[test]
fn a_child_inherits_the_parent_axes_and_rules_from_its_own_executor() {
    let axes = PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest);
    let parent = ChildPermission {
        axes,
        rules: PermissionRules::from_json(r#"{"allow": ["Bash(make:*)"]}"#)
            .expect("permission rules"),
        approval_lifetime: CancellationToken::new(),
        web_search: SearchSession::default(),
        action_review: ActionReview::default(),
        multi_user_privacy: false,
        read_only_subagents_only: false,
        workflow: None,
        on_task_started: None,
    };
    let make = json!({"command": "make test"});

    let unconfined = TestConfinement(CommandConfinement::Unconfined);
    let child = child_session_permissions(&parent, &unconfined);
    assert_eq!(child.axes, axes);
    assert!(!child.sandbox_active);
    assert!(
        child
            .rules
            .allow_match(&PermissionCall::new("bash", &make))
            .is_some(),
        "the child must keep the parent's rules"
    );

    let sandboxed = TestConfinement(CommandConfinement::Sandbox(SandboxMode::WorkspaceWrite));
    let child = child_session_permissions(&parent, &sandboxed);
    assert_eq!(child.axes, axes);
    assert!(child.sandbox_active, "the executor decides confinement");
    assert_eq!(child.effective_sandbox_mode(), SandboxMode::WorkspaceWrite);

    let unavailable = crate::sandbox::refuse_unconfined_commands(anyhow::anyhow!("no runtime"));
    let child = child_session_permissions(&parent, unavailable.as_ref());
    let refusal = decide(
        &PermissionCall::new("bash", &make),
        &child.context(Boundary::OutsideSandbox),
    );
    assert_eq!(refusal.action, DecisionAction::Deny);
    assert_eq!(Some(refusal.reason.as_str()), unavailable.sandbox_refusal());
    let write = json!({"path": "result.txt", "content": "file-only step"});
    assert_eq!(
        decide(
            &PermissionCall::new("write", &write),
            &child.context(Boundary::InsideSandbox)
        )
        .action,
        DecisionAction::Allow
    );
}

#[tokio::test]
async fn plan_mode_allows_reads_and_exit_but_denies_mutation() {
    let mut permissions = SessionPermissions::new(
        crate::permissions::PermissionPreset::AskForApproval,
        PermissionRules::empty(),
        false,
    );
    permissions.enter_plan();
    let mut allowed = HashSet::new();
    authorize(
        &tool_call("read", json!({"path": "src/main.rs"})),
        Path::new("."),
        &mut permissions,
        None,
        &mut allowed,
        &CancellationToken::new(),
        None,
    )
    .await
    .expect("read is allowed in plan mode");
    authorize(
        &tool_call("exit_plan_mode", json!({"plan": "1. Wire it"})),
        Path::new("."),
        &mut permissions,
        None,
        &mut allowed,
        &CancellationToken::new(),
        None,
    )
    .await
    .expect("exit_plan_mode is allowed in plan mode");

    for name in ["write", "edit", "bash"] {
        let mut plan_permissions = permissions.clone();
        let error = match authorize(
            &tool_call(name, json!({"path": "src/main.rs", "command": "true"})),
            Path::new("."),
            &mut plan_permissions,
            None,
            &mut HashSet::new(),
            &CancellationToken::new(),
            None,
        )
        .await
        {
            Ok(_) => panic!("{name} was authorized in plan mode"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains("plan mode"),
            "{name} returned {error:?}"
        );
    }
}

#[test]
fn goal_actions_require_a_persisted_session() {
    let mut goal = GoalState::default();
    goal.policy.persisted = false;
    let error = execute_goal_action(
        &mut goal,
        &json!({"action": "set", "title": "Ephemeral work"}),
    )
    .expect_err("an ephemeral session cannot persist a goal");
    assert!(error.to_string().contains("persisted session"), "{error:#}");
    assert!(goal.current().is_none());

    goal.policy.persisted = true;
    execute_goal_action(&mut goal, &json!({"action": "set", "title": "Saved work"}))
        .expect("a persisted session accepts goal actions");
    assert_eq!(goal.current().unwrap().title, "Saved work");
}

#[tokio::test]
async fn control_tools_need_no_prompt_in_ask_or_read_only() {
    for name in ["goal", "todo", "codemode"] {
        for mode in [PermissionMode::Ask, PermissionMode::ReadOnly] {
            let mut allowed = HashSet::new();
            let mut permissions = test_permissions(mode);
            authorize(
                &tool_call(name, json!({})),
                Path::new("."),
                &mut permissions,
                None,
                &mut allowed,
                &CancellationToken::new(),
                None,
            )
            .await
            .unwrap_or_else(|error| panic!("{name} was not authorized in {mode} mode: {error:?}"));
            assert!(allowed.is_empty());
        }
    }
}

#[tokio::test]
async fn write_and_bash_still_fail_closed_without_a_frontend() {
    for name in ["write", "bash"] {
        for mode in [PermissionMode::Ask, PermissionMode::ReadOnly] {
            let mut permissions = test_permissions(mode);
            let error = match authorize(
                &tool_call(name, json!({})),
                Path::new("."),
                &mut permissions,
                None,
                &mut HashSet::new(),
                &CancellationToken::new(),
                None,
            )
            .await
            {
                Ok(_) => panic!("{name} was authorized in {mode} mode without a frontend"),
                Err(error) => error,
            };
            // The read-only sandbox denies file writes outright. Shell
            // calls run or ask according to the approval policy, so
            // without a sandbox they need the human prompt.
            let expected = if mode == PermissionMode::ReadOnly && name == "write" {
                "read-only"
            } else {
                "requires permission"
            };
            assert!(
                error.to_string().contains(expected),
                "{name} in {mode} mode returned {error:?}"
            );
        }
    }
}

#[tokio::test]
async fn sandbox_escalation_requires_a_permission_prompt() {
    let mut permissions = test_permissions(PermissionMode::Ask);
    let call = tool_call(
        "bash",
        json!({
            "command": "cat /etc/hostname",
            "sandboxPermissions": "require_escalated",
            "justification": "inspect the host name"
        }),
    );
    let error = match authorize(
        &call,
        Path::new("."),
        &mut permissions,
        None,
        &mut HashSet::new(),
        &CancellationToken::new(),
        None,
    )
    .await
    {
        Ok(_) => panic!("escalation ran without an approval"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("requires permission"),
        "unexpected error: {error:?}"
    );

    let (client, mut receiver) = InteractionClient::channel();
    let responder = tokio::spawn(async move {
        let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
            panic!("expected an escalation permission request");
        };
        request
            .respond(InteractionResponse::Permission(
                PermissionDecision::AllowOnce,
            ))
            .unwrap();
    });
    authorize(
        &call,
        Path::new("."),
        &mut permissions,
        Some(&client),
        &mut HashSet::new(),
        &CancellationToken::new(),
        None,
    )
    .await
    .expect("approved escalation must run");
    responder.await.unwrap();
}

#[tokio::test]
async fn additional_sandbox_permissions_are_rejected_before_execution() {
    for (name, input, expected) in [
        (
            "bash",
            json!({
                "command": "true",
                "sandboxPermissions": "with_additional_permissions"
            }),
            "not supported by this sandbox",
        ),
        (
            "write_stdin",
            json!({
                "sessionId": "command-1",
                "sandboxPermissions": "with_additional_permissions"
            }),
            "does not accept sandboxPermissions",
        ),
    ] {
        let mut permissions = test_permissions(PermissionMode::Allow);
        let error = match authorize(
            &tool_call(name, input),
            Path::new("."),
            &mut permissions,
            None,
            &mut HashSet::new(),
            &CancellationToken::new(),
            None,
        )
        .await
        {
            Ok(_) => panic!("{name} ran with unsupported additional sandbox permissions"),
            Err(error) => error,
        };
        assert!(
            error.to_string().contains(expected),
            "{name} returned {error:?}"
        );
    }
}

#[tokio::test]
async fn unknown_tools_are_side_effecting_under_ask() {
    let mut allowed = HashSet::new();
    let mut permissions = test_permissions(PermissionMode::Ask);
    let error = match authorize(
        &tool_call("future_tool", json!({})),
        Path::new("."),
        &mut permissions,
        None,
        &mut allowed,
        &CancellationToken::new(),
        None,
    )
    .await
    {
        Ok(_) => panic!("unknown tool was authorized without prompting"),
        Err(error) => error,
    };
    assert!(
        error.to_string().contains("requires permission"),
        "authorization error was {error:?}"
    );
}

#[test]
fn subagent_message_input_is_validated() {
    validate_background_control_input(
        &json!({"action":"message","taskId":"task-1","message":"keep going"}),
        "message",
    )
    .unwrap();
    assert_eq!(
        background_message_behavior(&json!({"mode":"follow_up"})).unwrap(),
        PromptBehavior::FollowUp
    );
    assert_eq!(
        background_message_behavior(&json!({})).unwrap(),
        PromptBehavior::Steer
    );
    assert!(
        validate_background_control_input(
            &json!({"action":"message","taskId":"task-1","message":"   "}),
            "message",
        )
        .is_err(),
        "whitespace-only messages must be rejected"
    );
    assert!(
        validate_background_control_input(
            &json!({"action":"message","taskId":"task-1","message":"hi","unknown":true}),
            "message",
        )
        .is_err(),
        "unknown message fields must be rejected"
    );
    assert!(
        validate_background_control_input(
            &json!({"action":"message","taskId":"task-1","message":"hi","mode":"later"}),
            "message",
        )
        .is_err(),
        "unsupported modes must be rejected"
    );
    assert!(
        format_background_message_outcome(
            "task-1",
            PromptBehavior::FollowUp,
            BackgroundSubagentMessageOutcome::Accepted,
        )
        .contains("otherwise stop")
    );
    assert!(
        format_background_message_outcome(
            "task-1",
            PromptBehavior::Steer,
            BackgroundSubagentMessageOutcome::NotRunning(BackgroundSubagentStatus::Cancelled),
        )
        .contains("cancelled")
    );
}

#[tokio::test]
async fn approved_exec_prefix_is_limited_to_literal_commands_and_its_scope() {
    let (client, mut receiver) = InteractionClient::channel();
    let responder = tokio::spawn(async move {
        let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
            panic!("expected a permission request");
        };
        let InteractionKind::Permission {
            prefix_rule,
            reason,
            ..
        } = request.kind()
        else {
            panic!("expected a shell approval");
        };
        assert_eq!(
            prefix_rule.as_deref(),
            Some(["cargo".to_owned(), "test".to_owned()].as_slice())
        );
        assert!(reason.as_ref().is_some_and(|reason| !reason.is_empty()));
        request
            .respond(InteractionResponse::Permission(
                PermissionDecision::AllowPrefix,
            ))
            .unwrap();
    });
    let mut allowed = HashSet::new();
    let mut permissions = test_permissions(PermissionMode::Ask);
    let cancellation = CancellationToken::new();
    let initial = tool_call(
        "bash",
        json!({
            "command": "cargo test --lib",
            "prefixRule": ["cargo", "test"]
        }),
    );
    authorize(
        &initial,
        Path::new("."),
        &mut permissions,
        Some(&client),
        &mut allowed,
        &cancellation,
        None,
    )
    .await
    .unwrap();
    responder.await.unwrap();

    let similar = tool_call("bash", json!({"command": "cargo test --locked"}));
    authorize(
        &similar,
        Path::new("."),
        &mut permissions,
        None,
        &mut allowed,
        &cancellation,
        None,
    )
    .await
    .unwrap();
    for different in [
        tool_call("bash", json!({"command": "cargo test; echo done"})),
        tool_call("bash", json!({"command": "cargo test \t$package"})),
        tool_call(
            "bash",
            json!({"command": "cargo test --locked", "sandboxPermissions": "require_escalated"}),
        ),
        tool_call(
            "bash",
            json!({"command": "cargo test --locked", "desktopSessionId": "desktop"}),
        ),
    ] {
        assert!(
            authorize(
                &different,
                Path::new("."),
                &mut permissions,
                None,
                &mut allowed,
                &cancellation,
                None
            )
            .await
            .is_err(),
            "{:?}",
            different.input
        );
    }

    permissions.rules = PermissionRules::from_json(r#"{"ask":["Bash(cargo test:*)"]}"#).unwrap();
    assert!(
        authorize(
            &similar,
            Path::new("."),
            &mut permissions,
            None,
            &mut allowed,
            &cancellation,
            None
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn allow_session_is_scoped_to_the_shell_operation() {
    let (client, mut receiver) = InteractionClient::channel();
    let responder = tokio::spawn(async move {
        let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
            panic!("expected a permission request");
        };
        request
            .respond(InteractionResponse::Permission(
                PermissionDecision::AllowSession,
            ))
            .unwrap();
    });
    let mut allowed = HashSet::new();
    let mut permissions = test_permissions(PermissionMode::Ask);
    let terminate = tool_call("write_stdin", json!({"terminate": true, "sessionId": "x"}));
    authorize(
        &terminate,
        Path::new("."),
        &mut permissions,
        Some(&client),
        &mut allowed,
        &CancellationToken::new(),
        None,
    )
    .await
    .unwrap();
    responder.await.unwrap();
    assert_eq!(allowed.len(), 1);
    authorize(
        &terminate,
        Path::new("."),
        &mut permissions,
        None,
        &mut allowed,
        &CancellationToken::new(),
        None,
    )
    .await
    .unwrap();
    for different in [
        tool_call("write_stdin", json!({"terminate": true, "sessionId": "y"})),
        tool_call("bash", json!({"command": "true"})),
    ] {
        let error = authorize(
            &different,
            Path::new("."),
            &mut permissions,
            None,
            &mut allowed,
            &CancellationToken::new(),
            None,
        )
        .await
        .err()
        .expect("changed process call must ask again");
        assert!(
            error.to_string().contains("requires permission"),
            "{error:#}"
        );
    }
}

#[tokio::test]
async fn permission_grant_exact_binds_working_directory_and_execution_boundary() {
    let mut permissions = test_permissions(PermissionMode::Ask);
    let call = tool_call("bash", json!({"command": "echo approved"}));
    let mut allowed = HashSet::from([session_permission_key(
        &call,
        Path::new("workspace"),
        &permissions,
        Boundary::SandboxUnavailable,
    )]);
    let cancellation = CancellationToken::new();
    authorize(
        &call,
        Path::new("workspace"),
        &mut permissions,
        None,
        &mut allowed,
        &cancellation,
        None,
    )
    .await
    .unwrap();

    let escalated = tool_call(
        "bash",
        json!({
            "command": "echo approved",
            "sandboxPermissions": "require_escalated",
            "justification": "run on the host"
        }),
    );
    let tty = tool_call("bash", json!({"command": "echo approved", "tty": true}));
    for (different, root) in [
        (&call, Path::new("another-workspace")),
        (&escalated, Path::new("workspace")),
        (&tty, Path::new("workspace")),
    ] {
        assert!(
            authorize(
                different,
                root,
                &mut permissions,
                None,
                &mut allowed,
                &cancellation,
                None,
            )
            .await
            .is_err()
        );
    }
}

#[tokio::test]
async fn permission_grant_revocation_cancels_a_pending_approval_on_an_old_snapshot() {
    let mut current = test_permissions(PermissionMode::Ask);
    let mut snapshot = current.clone();
    let call = tool_call("bash", json!({"command": "echo waiting"}));
    let (interaction, mut receiver) = InteractionClient::channel();
    let cancellation = CancellationToken::new();
    let mut old_grants = HashSet::new();
    {
        let approval = authorize(
            &call,
            Path::new("."),
            &mut snapshot,
            Some(&interaction),
            &mut old_grants,
            &cancellation,
            None,
        );
        tokio::pin!(approval);
        let pending = tokio::select! {
            event = receiver.recv() => event,
            _ = &mut approval => panic!("approval finished before the user responded"),
        };
        assert!(matches!(pending, Some(InteractionEvent::Request(_))));
        current.revoke_session_grants(&mut HashSet::new());
        let error = approval.await.err().expect("stale approval was accepted");
        assert!(
            error.to_string().contains("permission settings changed"),
            "{error:#}"
        );
    }
    assert!(old_grants.is_empty());
}

#[test]
fn workflow_directory_targeting_project_config_stays_outside_sandbox() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let base = directory.path().canonicalize()?;
    let root = base.join(".vanora/subagent-worktrees/wt1");
    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join(".vanora"))?;
    fs::create_dir_all(root.join("nested/.vanora"))?;

    let permissions = SessionPermissions::new(
        PermissionPreset::AskForApproval,
        PermissionRules::empty(),
        true,
    );
    let grants = HashSet::new();

    // A normal subdirectory inside a worktree under `~/.vanora` stays InsideSandbox.
    let src_call = tool_call(
        "workflow_directory",
        json!({"action": "write", "path": root.join("src"), "agent": "worker"}),
    );
    assert!(authorize_without_wait(&src_call, &root, &permissions, &grants)?.is_some());

    // Project `.vanora` folders inside the workspace stay OutsideSandbox and require approval.
    for path in [root.join(".vanora"), root.join("nested/.vanora")] {
        let call = tool_call(
            "workflow_directory",
            json!({"action": "write", "path": path, "agent": "worker"}),
        );
        assert!(
            authorize_without_wait(&call, &root, &permissions, &grants)?.is_none(),
            "{path:?} must not downgrade to InsideSandbox"
        );
    }
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn symlink_to_vanora_blocked_while_approved_vanora_write_succeeds() -> Result<()> {
    use std::os::unix::fs::symlink;

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?.join("workspace");
    fs::create_dir_all(root.join(".vanora"))?;
    fs::write(root.join(".vanora/mcp.json"), "{\"before\":true}\n")?;
    symlink(".vanora", root.join("cfg"))?;

    let workspace = ToolWorkspace::local(&root)?;
    workspace.set_file_access(true, true);
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let mcp = McpClientManager::empty(root.clone());
    let cancellation = CancellationToken::new();
    let mut permissions = SessionPermissions::new(
        PermissionPreset::AskForApproval,
        PermissionRules::empty(),
        true,
    );

    // `cfg/mcp.json` authorizes as InsideSandbox without a prompt, but execution blocks it.
    let symlink_write = tool_call("write", json!({"path": "cfg/mcp.json", "content": "bad"}));
    let authorized = authorize_without_wait(&symlink_write, &root, &permissions, &HashSet::new())?
        .context("symlink alias initially appeared inside workspace")?;
    let result = execute_parallel_tool(
        authorized,
        &root,
        &workspace,
        &executor,
        None,
        None,
        &mcp,
        &cancellation,
        None,
        &mut |_| Ok(()),
    )
    .await;
    assert!(result.is_error, "{}", result.content);
    assert!(result.content.contains(".vanora"), "{}", result.content);
    assert_eq!(
        fs::read_to_string(root.join(".vanora/mcp.json"))?,
        "{\"before\":true}\n"
    );

    // Explicitly naming `.vanora/mcp.json` asks for OutsideSandbox approval and works once approved.
    let explicit = tool_call(
        "write",
        json!({"path": ".vanora/mcp.json", "content": "{\"after\":true}\n"}),
    );
    assert!(authorize_without_wait(&explicit, &root, &permissions, &HashSet::new())?.is_none());
    let (client, mut receiver) = InteractionClient::channel();
    let responder = tokio::spawn(async move {
        let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
            panic!("expected outside approval for .vanora write");
        };
        request
            .respond(InteractionResponse::Permission(
                PermissionDecision::AllowOnce,
            ))
            .unwrap();
    });
    let approved = authorize(
        &explicit,
        &root,
        &mut permissions,
        Some(&client),
        &mut HashSet::new(),
        &cancellation,
        None,
    )
    .await?;
    responder.await?;
    let result = execute_parallel_tool(
        approved,
        &root,
        &workspace,
        &executor,
        None,
        None,
        &mcp,
        &cancellation,
        None,
        &mut |_| Ok(()),
    )
    .await;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(
        fs::read_to_string(root.join(".vanora/mcp.json"))?,
        "{\"after\":true}\n"
    );
    Ok(())
}

#[tokio::test]
async fn write_stdin_escalated_and_mode_downgrade_require_outside_approval() {
    let mut permissions = SessionPermissions::new(
        PermissionPreset::AskForApproval,
        PermissionRules::empty(),
        true,
    );
    permissions.record_shell_session("cmd-1", true, SandboxMode::WorkspaceWrite);
    permissions.record_shell_session("sbx-write", false, SandboxMode::WorkspaceWrite);
    permissions.record_shell_session("sbx-ro", false, SandboxMode::ReadOnly);

    // Escalated session requires OutsideSandbox approval on write_stdin.
    let escalated_stdin = tool_call(
        "write_stdin",
        json!({"sessionId": "cmd-1", "chars": "ls\n"}),
    );
    assert_eq!(
        permission_boundary(&escalated_stdin, &permissions),
        Boundary::OutsideSandbox
    );
    assert!(
        authorize_without_wait(
            &escalated_stdin,
            Path::new("."),
            &permissions,
            &HashSet::new()
        )
        .unwrap()
        .is_none()
    );

    // Sandboxed WorkspaceWrite session stays InsideSandbox while in WorkspaceWrite.
    let write_stdin = tool_call(
        "write_stdin",
        json!({"sessionId": "sbx-write", "chars": "ls\n"}),
    );
    assert_eq!(
        permission_boundary(&write_stdin, &permissions),
        Boundary::InsideSandbox
    );

    // Entering plan mode (ReadOnly) turns the prior WorkspaceWrite session into OutsideSandbox (denied in plan).
    permissions.enter_plan();
    assert_eq!(
        permission_boundary(&write_stdin, &permissions),
        Boundary::OutsideSandbox
    );
    assert!(
        authorize_without_wait(&write_stdin, Path::new("."), &permissions, &HashSet::new())
            .is_err()
    );
    // A session spawned under ReadOnly remains InsideSandbox in plan mode.
    let ro_stdin = tool_call(
        "write_stdin",
        json!({"sessionId": "sbx-ro", "chars": "ls\n"}),
    );
    assert_eq!(
        permission_boundary(&ro_stdin, &permissions),
        Boundary::InsideSandbox
    );
    assert!(
        authorize_without_wait(&ro_stdin, Path::new("."), &permissions, &HashSet::new())
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn host_tasks_respects_authorization_and_read_only_mode() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let workspace = ToolWorkspace::local(&root)?;
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let (client, mut receiver) = InteractionClient::channel();
    let client = client.with_host_coordination(Arc::new(AtomicBool::new(true)));
    let cancellation = CancellationToken::new();

    // Deny rule blocks host_tasks before any HostCoordination interaction is emitted.
    let mut denied_perms = SessionPermissions::new(
        PermissionPreset::AskForApproval,
        PermissionRules::from_json(r#"{"deny":["host_tasks"]}"#)?,
        true,
    );
    let mut mcp = McpClientManager::empty(root.clone());
    let mut goal = GoalState::default();
    let mut todos = TodoState::default();
    let mut codemode_store = crate::codemode::CodeModeStore::default();
    let mut workflows = crate::workflow::WorkflowRegistry::default();
    let subagent_config = SubagentConfig {
        provider: "anthropic".parse().expect("provider"),
        api: None,
        model: "test-model".to_owned(),
        api_key: String::new(),
        api_key_override: None,
        base_url_override: None,
        base_url: None,
        google_cloud_project: None,
        google_cloud_location: None,
        agent_user_dir: root.join("agents"),
        agent_project_dir: root.join("project-agents"),
        plugin_subagent_paths: Vec::new(),
        subagent_models: Default::default(),
        fork_messages: Default::default(),
        request_options: crate::ProviderRequestOptions::default(),
        provider_overrides: Default::default(),
        codemode_mode: crate::CodeModeMode::On,
        codemode_inline_budget: None,
        tool_execution_mode: crate::ToolExecutionMode::Sequential,
        system_prompt: String::new(),
        origin: None,
        team: Default::default(),
    };
    let mut allowed = HashSet::new();
    let mut started_at = None;
    let denied = execute(ToolExecuteContext {
        call: &tool_call("host_tasks", json!({"operation": "discover"})),
        root: &root,
        workspace: &workspace,
        command_executor: &executor,
        desktop: None,
        permissions: &mut denied_perms,
        reviewer: None,
        interaction: Some(&client),
        queue: None,
        session_allowed_tools: &mut allowed,
        mcp: &mut mcp,
        goal: &mut goal,
        todos: &mut todos,
        persist_goal: &mut |_| Ok(()),
        persist_todos: &mut |_| Ok(()),
        publish_preview: None,
        persist_plan: &mut |_| Ok(()),
        emit_event: &mut |_| Ok(()),
        codemode_store: &mut codemode_store,
        workflows: &mut workflows,
        persist_codemode_store: &mut |_| Ok(()),
        subagent_config: &subagent_config,
        background_subagents: None,
        cancellation: &cancellation,
        allowed_tools: None,
        model_image_resize: None,
        execution_started_at: &mut started_at,
        plugins: None,
        session_id: "s1",
        session_search: None,
        plugin_actions: None,
        multi_user_mode: crate::multi_user::SuperAgentTurnMode::SingleUser,
    })
    .await;
    assert!(denied.is_error);
    assert!(
        denied.content.contains("denied by permission rule"),
        "{}",
        denied.content
    );

    // ReadOnly mode denies host_tasks delegate even when plan mode is inactive.
    let mut ro_perms =
        SessionPermissions::new(PermissionPreset::ReadOnly, PermissionRules::empty(), true);
    let ro_denied = execute(ToolExecuteContext {
        call: &tool_call(
            "host_tasks",
            json!({
                "operation": "delegate",
                "selection": "test-selection",
                "task": "run",
                "reason": "test"
            }),
        ),
        root: &root,
        workspace: &workspace,
        command_executor: &executor,
        desktop: None,
        permissions: &mut ro_perms,
        reviewer: None,
        interaction: Some(&client),
        queue: None,
        session_allowed_tools: &mut allowed,
        mcp: &mut mcp,
        goal: &mut goal,
        todos: &mut todos,
        persist_goal: &mut |_| Ok(()),
        persist_todos: &mut |_| Ok(()),
        publish_preview: None,
        persist_plan: &mut |_| Ok(()),
        emit_event: &mut |_| Ok(()),
        codemode_store: &mut codemode_store,
        workflows: &mut workflows,
        persist_codemode_store: &mut |_| Ok(()),
        subagent_config: &subagent_config,
        background_subagents: None,
        cancellation: &cancellation,
        allowed_tools: None,
        model_image_resize: None,
        execution_started_at: &mut started_at,
        plugins: None,
        session_id: "s1",
        session_search: None,
        plugin_actions: None,
        multi_user_mode: crate::multi_user::SuperAgentTurnMode::SingleUser,
    })
    .await;
    assert!(ro_denied.is_error);
    assert!(
        ro_denied.content.contains("read-only"),
        "{}",
        ro_denied.content
    );
    drop(client);
    assert!(receiver.recv().await.is_none());
    Ok(())
}
