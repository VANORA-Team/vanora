use std::{fs, sync::atomic::AtomicBool};

use rstest::rstest;

use crate::runtime::{
    InteractionEvent, tool_command::LocalToolCommandExecutor, tool_fs::link_directory,
};

use super::grep::MAX_GREP_LINE_BYTES;
use super::*;
use crate::runtime::permissions::{
    ApprovalPolicy, PermissionAxes, PermissionPreset, ReviewFuture, SandboxMode,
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
    assert!(outcome.is_err());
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
    let mut allowed = HashSet::new();
    let cancellation = CancellationToken::new();
    // A host-task command needs the host's approval whether or not a sandbox
    // could confine it.
    for (call, sandbox_active) in [
        (review_call(), true),
        (tool_call("bash", json!({"command": "echo ready"})), false),
    ] {
        permissions.sandbox_active = sandbox_active;
        assert!(
            authorize(
                &call,
                &checkout,
                &mut permissions,
                None,
                &mut allowed,
                &cancellation,
                None,
            )
            .await
            .is_err(),
            "command ran without approval"
        );

        let (client, mut receiver) = InteractionClient::channel();
        let responder = tokio::spawn(async move {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("expected the host's command approval");
            };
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

    assert!(
        authorize(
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
        .is_err(),
        "outside file write was authorized"
    );
    Ok(())
}

#[tokio::test]
async fn auto_review_allow_authorizes_without_a_prompt() {
    let mut permissions = review_permissions();
    let mut allowed = HashSet::new();
    let allow = FixedReviewer(ReviewDecision::Allow);
    let authorized = authorize(
        &review_call(),
        Path::new("."),
        &mut permissions,
        None,
        &mut allowed,
        &CancellationToken::new(),
        Some(&allow),
    )
    .await
    .expect("automatic review allowed the call");
    assert_eq!(authorized.call().name, "bash");
    assert!(allowed.is_empty());

    // Deny blocks the call. Ask, and a missing reviewer, fall back to the human
    // frontend, which is absent here, so the call stays unauthorized.
    let deny = FixedReviewer(ReviewDecision::Deny);
    let ask = FixedReviewer(ReviewDecision::Ask);
    for (decision, reviewer) in [
        ("deny", Some(&deny as &dyn AutoReviewer)),
        ("ask", Some(&ask as &dyn AutoReviewer)),
        ("missing reviewer", None),
    ] {
        assert!(
            authorize(
                &review_call(),
                Path::new("."),
                &mut permissions,
                None,
                &mut HashSet::new(),
                &CancellationToken::new(),
                reviewer,
            )
            .await
            .is_err(),
            "a {decision} review must not run the call without a frontend"
        );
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

/// Authorize and run one patch through the same entry points the agent loop uses.
async fn run_patch(
    root: &std::path::Path,
    workspace: &ToolWorkspace,
    permissions: &SessionPermissions,
    patch: &str,
) -> Result<ToolResult> {
    let call = tool_call(
        crate::runtime::tools::APPLY_PATCH_TOOL_NAME,
        json!({"input": patch}),
    );
    run_call(root, workspace, permissions, &call).await
}

/// Authorize and run one call the way the agent loop and CodeMode do.
async fn run_call(
    root: &std::path::Path,
    workspace: &ToolWorkspace,
    permissions: &SessionPermissions,
    call: &ToolCall,
) -> Result<ToolResult> {
    let authorized = authorize_without_wait(call, root, permissions, &HashSet::new())?
        .context("the call unexpectedly needs approval")?;
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let mcp = McpClientManager::empty(root.to_path_buf());
    Ok(execute_parallel_tool(
        authorized,
        root,
        workspace,
        &executor,
        None,
        None,
        &mcp,
        &CancellationToken::new(),
        None,
        &mut |_| Ok(()),
    )
    .await)
}

/// Scripts, plugins, and parallel batches reach a tool only through this
/// dispatcher once it counts as stateless.
#[tokio::test]
async fn every_stateless_tool_can_be_dispatched() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let workspace = ToolWorkspace::local(root)?;
    let permissions = test_permissions(PermissionMode::Allow);
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let mcp = McpClientManager::empty(root.to_path_buf());
    for tool in definitions() {
        if !is_stateless_tool(&tool.name) {
            continue;
        }
        // Without arguments a tool refuses the call before it does anything.
        let call = tool_call(&tool.name, json!({}));
        let result = dispatch_stateless(
            &AuthorizedCall::new(&call, &permissions, Boundary::InsideSandbox),
            root,
            &workspace,
            &executor,
            None,
            None,
            &mcp,
            &CancellationToken::new(),
            None,
            &mut |_| Ok(()),
        )
        .await;
        assert!(result.is_some(), "{} cannot be dispatched", tool.name);
    }
    Ok(())
}

#[tokio::test]
async fn apply_patch_adds_updates_moves_and_deletes_in_one_call() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    fs::write(
        root.join("main.rs"),
        "fn main() {\n    let timeout = 30;\n}\n",
    )?;
    fs::write(root.join("old.rs"), "old\n")?;
    fs::write(root.join("obsolete.rs"), "gone\n")?;
    let workspace = ToolWorkspace::local(&root)?;
    let permissions = SessionPermissions::new(
        PermissionPreset::FullAccess,
        PermissionRules::empty(),
        false,
    );
    let result = run_patch(
        &root,
        &workspace,
        &permissions,
        "*** Begin Patch\n\
         *** Add File: config.rs\n\
         +pub const TIMEOUT: u64 = 60;\n\
         *** Update File: main.rs\n\
         @@\n\
         -    let timeout = 30;\n\
         +    let timeout = 60;\n\
         *** Update File: old.rs\n\
         *** Move to: new.rs\n\
         @@\n\
         -old\n\
         +new\n\
         *** Delete File: obsolete.rs\n\
         *** End Patch\n",
    )
    .await?;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(
        fs::read_to_string(root.join("config.rs"))?,
        "pub const TIMEOUT: u64 = 60;\n"
    );
    assert_eq!(
        fs::read_to_string(root.join("main.rs"))?,
        "fn main() {\n    let timeout = 60;\n}\n"
    );
    assert_eq!(fs::read_to_string(root.join("new.rs"))?, "new\n");
    assert!(!root.join("old.rs").exists());
    assert!(!root.join("obsolete.rs").exists());
    // The model-facing summary names every file, as Codex's does.
    let details = result.details.context("the patch reports its files")?;
    assert_eq!(details["applyPatch"]["added"], 1);
    assert_eq!(details["applyPatch"]["modified"], 2);
    assert_eq!(details["applyPatch"]["deleted"], 1);
    assert_eq!(details["applyPatch"]["moved"], 1);
    // A deleted file quotes the lines it removed, so the card can show them.
    let deleted = details["files"]
        .as_array()
        .and_then(|files| files.iter().find(|file| file["path"] == "obsolete.rs"))
        .context("the deleted file is reported")?;
    assert_eq!(deleted["action"], "deleted");
    assert_eq!(deleted["removedLines"], 1);
    assert_eq!(deleted["diff"], "-gone");
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn a_patch_move_keeps_the_files_mode() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let script = root.join("run.sh");
    fs::write(&script, "#!/bin/sh\necho hi\n")?;
    fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
    let workspace = ToolWorkspace::local(&root)?;
    let permissions = SessionPermissions::new(
        PermissionPreset::FullAccess,
        PermissionRules::empty(),
        false,
    );
    let result = run_patch(
        &root,
        &workspace,
        &permissions,
        "*** Begin Patch\n\
         *** Update File: run.sh\n\
         *** Move to: bin/run.sh\n\
         @@\n\
         -echo hi\n\
         +echo hello\n\
         *** End Patch\n",
    )
    .await?;
    assert!(!result.is_error, "{}", result.content);
    // A copy-then-delete move would hand the destination the default mode.
    let moved = root.join("bin/run.sh");
    assert_eq!(fs::read_to_string(&moved)?, "#!/bin/sh\necho hello\n");
    assert_eq!(fs::metadata(&moved)?.permissions().mode() & 0o777, 0o755);
    assert!(!script.exists());
    Ok(())
}

#[tokio::test]
async fn apply_patch_writes_nothing_when_one_hunk_does_not_match() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    fs::write(root.join("first.txt"), "one\n")?;
    fs::write(root.join("second.txt"), "two\n")?;
    let workspace = ToolWorkspace::local(&root)?;
    let permissions = SessionPermissions::new(
        PermissionPreset::FullAccess,
        PermissionRules::empty(),
        false,
    );
    let result = run_patch(
        &root,
        &workspace,
        &permissions,
        "*** Begin Patch\n\
         *** Update File: first.txt\n\
         @@\n\
         -one\n\
         +ONE\n\
         *** Update File: second.txt\n\
         @@\n\
         -missing\n\
         +MISSING\n\
         *** End Patch\n",
    )
    .await?;
    assert!(result.is_error, "an unmatched hunk must fail the patch");
    assert!(result.content.contains("second.txt"), "{}", result.content);
    assert_eq!(fs::read_to_string(root.join("first.txt"))?, "one\n");
    assert_eq!(fs::read_to_string(root.join("second.txt"))?, "two\n");
    Ok(())
}

#[tokio::test]
async fn a_patch_replaces_an_existing_file_like_codex() -> Result<()> {
    // `Add File` writes the file a patch names, so it replaces one that is
    // already there; the result says so instead of hiding it.
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    fs::write(root.join("keep.txt"), "keep\n")?;
    let workspace = ToolWorkspace::local(&root)?;
    let permissions = SessionPermissions::new(
        PermissionPreset::FullAccess,
        PermissionRules::empty(),
        false,
    );
    let result = run_patch(
        &root,
        &workspace,
        &permissions,
        "*** Begin Patch\n*** Add File: keep.txt\n+replaced\n*** End Patch\n",
    )
    .await?;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(fs::read_to_string(root.join("keep.txt"))?, "replaced\n");
    let details = result.details.context("the patch reports its files")?;
    assert_eq!(details["files"][0]["replaced"], true);
    assert!(
        result.content.contains("(replaced an existing file)"),
        "{}",
        result.content
    );
    Ok(())
}

/// A changed file is written back as a whole, so what its text cannot hold
/// would be lost far away from the change.
#[tokio::test]
async fn a_file_in_another_encoding_is_not_rewritten_as_utf8() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let file = root.join("config.ini");
    let workspace = ToolWorkspace::local(&root)?;
    let permissions = test_permissions(PermissionMode::Allow);
    let edit = tool_call(
        "edit",
        json!({"path": "config.ini", "oldText": "port=1", "newText": "port=2"}),
    );
    let patch = "*** Begin Patch\n*** Update File: config.ini\n@@\n-port=1\n+port=2\n*** End Patch";
    let update = tool_call(APPLY_PATCH_TOOL_NAME, json!({"input": patch}));

    // The name is written in GBK.
    let gbk = b"name=\xc4\xe3\xba\xc3\nport=1\n";
    fs::write(&file, gbk)?;
    for call in [&edit, &update] {
        let result = run_call(&root, &workspace, &permissions, call).await?;
        assert!(
            result.is_error && result.content.contains("UTF-8"),
            "{}",
            result.content
        );
        assert_eq!(fs::read(&file)?, gbk);
    }

    // Replacing or deleting the whole file does not need its text.
    for (patch, left) in [
        ("*** Add File: config.ini\n+port=2", Some("port=2\n")),
        ("*** Delete File: config.ini", None),
    ] {
        fs::write(&file, gbk)?;
        let patch = format!("*** Begin Patch\n{patch}\n*** End Patch");
        let result = run_patch(&root, &workspace, &permissions, &patch).await?;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(fs::read_to_string(&file).ok().as_deref(), left);
    }

    // A byte order mark and CRLF line endings are no other encoding.
    for call in [&edit, &update] {
        fs::write(&file, "\u{feff}name=你好\r\nport=1\r\n")?;
        let result = run_call(&root, &workspace, &permissions, call).await?;
        assert!(!result.is_error, "{}", result.content);
        assert_eq!(
            fs::read_to_string(&file)?,
            "\u{feff}name=你好\r\nport=2\r\n"
        );
    }
    Ok(())
}

/// A frontend that keeps no unsaved buffers, so only its presence matters here.
struct AttachedFrontend;

impl crate::runtime::EditorBuffers for AttachedFrontend {
    fn read_text<'a>(
        &'a self,
        _path: &'a std::path::Path,
    ) -> crate::runtime::tool_fs::ToolFileSystemFuture<'a, Option<String>> {
        Box::pin(async { Ok(None) })
    }
}

#[tokio::test]
async fn a_patch_reports_whole_file_text_only_with_a_frontend() -> Result<()> {
    for (attached, expected) in [(false, false), (true, true)] {
        let directory = tempfile::tempdir()?;
        let root = directory.path().canonicalize()?;
        fs::write(root.join("doc.txt"), "before\n")?;
        let mut workspace = ToolWorkspace::local(&root)?;
        if attached {
            workspace.set_editor_buffers(Arc::new(AttachedFrontend));
        }
        let permissions = SessionPermissions::new(
            PermissionPreset::FullAccess,
            PermissionRules::empty(),
            false,
        );
        let result = run_patch(
            &root,
            &workspace,
            &permissions,
            "*** Begin Patch\n\
             *** Update File: doc.txt\n\
             @@\n\
             -before\n\
             +after\n\
             *** End Patch\n",
        )
        .await?;
        assert!(!result.is_error, "{}", result.content);
        let details = result.details.context("the patch reports its files")?;
        let file = &details["files"][0];
        assert_eq!(
            file.get("oldText").and_then(Value::as_str),
            expected.then_some("before\n"),
            "attached: {attached}"
        );
        assert_eq!(
            file.get("newText").and_then(Value::as_str),
            expected.then_some("after\n"),
            "attached: {attached}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn repeated_operations_on_one_file_apply_in_patch_order() -> Result<()> {
    // Codex replays the patch in order, so a second entry for the same file
    // continues from the first instead of reading the stale disk content.
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    fs::write(root.join("doc.txt"), "one\nthree\n")?;
    fs::write(root.join("gone.txt"), "bye\n")?;
    let workspace = ToolWorkspace::local(&root)?;
    let permissions = SessionPermissions::new(
        PermissionPreset::FullAccess,
        PermissionRules::empty(),
        false,
    );
    let result = run_patch(
        &root,
        &workspace,
        &permissions,
        "*** Begin Patch\n\
         *** Update File: doc.txt\n\
         @@\n\
         -one\n\
         +two\n\
         *** Update File: doc.txt\n\
         @@\n\
         -three\n\
         +four\n\
         *** Update File: gone.txt\n\
         @@\n\
         -bye\n\
         +bye again\n\
         *** Delete File: gone.txt\n\
         *** End Patch\n",
    )
    .await?;
    assert!(!result.is_error, "{}", result.content);
    assert_eq!(fs::read_to_string(root.join("doc.txt"))?, "two\nfour\n");
    assert!(!root.join("gone.txt").exists());
    Ok(())
}

/// Git Bash prints `/c/…` and `/tmp/…`, which mean other places to Windows. A
/// path that a command printed has to open the same file in a file tool, and
/// has to meet the same rules as its native spelling.
#[cfg(windows)]
#[tokio::test]
async fn paths_that_git_bash_prints_work_in_file_tools() -> Result<()> {
    use crate::runtime::tool_shell::{ToolShellKind, tool_shell};

    if tool_shell().kind() != ToolShellKind::WindowsBash {
        return Ok(());
    }
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    fs::write(root.join("out.log"), "built\n")?;
    fs::create_dir(root.join("Private"))?;
    fs::write(root.join("Private").join("key"), "secret\n")?;
    let workspace = ToolWorkspace::local(&root)?;
    let rules = PermissionRules::from_value(&json!({"deny": ["Read(private/**)"]}))?;
    let permissions = SessionPermissions::new(PermissionPreset::FullAccess, rules, false);

    let shell = tool_call("bash", json!({"command": "pwd"}));
    let printed = run_call(&root, &workspace, &permissions, &shell).await?;
    let folder = printed.content.trim();
    assert!(folder.starts_with('/'), "{folder}");
    let read = |file: &str| tool_call("read", json!({"path": format!("{folder}/{file}")}));

    let log = run_call(&root, &workspace, &permissions, &read("out.log")).await?;
    assert!(
        !log.is_error && log.content.contains("built"),
        "{}",
        log.content
    );
    let key = authorize_without_wait(&read("Private/key"), &root, &permissions, &HashSet::new());
    assert!(key.is_err(), "a deny rule covers every spelling of a file");
    Ok(())
}

#[test]
fn apply_patch_obeys_the_rules_that_guard_edit_and_write() -> Result<()> {
    let rules = PermissionRules::from_value(&json!({
        "deny": ["Edit(private/**)"],
        "ask": ["Write(notes.txt)"],
    }))?;
    let permissions = SessionPermissions::new(PermissionPreset::AskForApproval, rules, true);
    let root = std::path::Path::new(".");
    let patch = |files: &str| {
        tool_call(
            crate::runtime::tools::APPLY_PATCH_TOOL_NAME,
            json!({"input": files}),
        )
    };
    let denied =
        patch("*** Begin Patch\n*** Update File: private/gen.rs\n@@\n-a\n+b\n*** End Patch\n");
    let error = match authorize_without_wait(&denied, root, &permissions, &HashSet::new()) {
        Err(error) => error,
        Ok(_) => panic!("an Edit deny rule must cover a patch"),
    };
    assert!(error.to_string().contains("private"), "{error}");

    let asked = patch("*** Begin Patch\n*** Add File: notes.txt\n+x\n*** End Patch\n");
    assert!(
        authorize_without_wait(&asked, root, &permissions, &HashSet::new())?.is_none(),
        "a Write ask rule must cover a patch"
    );

    // One allowed file does not buy the patch a denied neighbour.
    let mixed = patch(
        "*** Begin Patch\n\
         *** Add File: src/ok.rs\n+x\n\
         *** Delete File: .git/config\n\
         *** End Patch\n",
    );
    let error = match authorize_without_wait(&mixed, root, &permissions, &HashSet::new()) {
        Err(error) => error,
        Ok(_) => panic!("a protected path in any operation must deny the patch"),
    };
    assert!(error.to_string().contains("protected"), "{error}");
    Ok(())
}

#[test]
fn apply_patch_move_targets_are_checked_like_the_source() -> Result<()> {
    let permissions = SessionPermissions::new(
        PermissionPreset::AskForApproval,
        PermissionRules::empty(),
        false,
    );
    let call = tool_call(
        crate::runtime::tools::APPLY_PATCH_TOOL_NAME,
        json!({"input": "*** Begin Patch\n*** Update File: inside.rs\n*** Move to: ../escape.rs\n@@\n-a\n+b\n*** End Patch\n"}),
    );
    assert!(
        authorize_without_wait(
            &call,
            std::path::Path::new("."),
            &permissions,
            &HashSet::new()
        )?
        .is_none(),
        "moving a file out of the workspace needs approval"
    );
    Ok(())
}

#[test]
fn a_read_only_sandbox_denies_a_patch() -> Result<()> {
    let permissions = SessionPermissions::from_axes(
        PermissionAxes::new(SandboxMode::ReadOnly, ApprovalPolicy::Never),
        PermissionRules::empty(),
        false,
    );
    let call = tool_call(
        crate::runtime::tools::APPLY_PATCH_TOOL_NAME,
        json!({"input": "*** Begin Patch\n*** Add File: new.rs\n+x\n*** End Patch\n"}),
    );
    let error = match authorize_without_wait(
        &call,
        std::path::Path::new("."),
        &permissions,
        &HashSet::new(),
    ) {
        Err(error) => error,
        Ok(_) => panic!("a read-only session must not patch files"),
    };
    assert!(error.to_string().contains("read-only"), "{error}");
    Ok(())
}

#[test]
fn a_restricted_tool_list_can_still_name_the_patch_tool() -> Result<()> {
    // A subagent that names `apply_patch` gets it; one that names only the
    // exact-text tools does not silently gain the patch tool.
    let patch_only = definitions_for(Some(
        &[crate::runtime::tools::APPLY_PATCH_TOOL_NAME.to_owned()].into(),
    ))?;
    assert_eq!(patch_only.len(), 1);
    assert_eq!(
        patch_only[0].name,
        crate::runtime::tools::APPLY_PATCH_TOOL_NAME
    );
    let exact_text = definitions_for(Some(&["write".to_owned()].into()))?;
    assert!(
        exact_text
            .iter()
            .all(|tool| tool.name != crate::runtime::tools::APPLY_PATCH_TOOL_NAME),
        "naming write must not add apply_patch"
    );
    Ok(())
}

#[test]
fn the_patch_tool_offers_grammar_and_function_calling() -> Result<()> {
    let spec = definitions()
        .into_iter()
        .find(|tool| tool.name == crate::runtime::tools::APPLY_PATCH_TOOL_NAME)
        .context("the patch tool is part of the built-in catalog")?;
    // A model with grammar tools streams the raw patch text into `input`.
    let grammar = crate::runtime::tool_sampling::resolve_grammar_constrained_sampling(&spec, true)?
        .context("a grammar-capable model uses the patch grammar")?;
    assert_eq!(grammar.syntax, "lark");
    assert_eq!(grammar.input_property, "input");
    assert!(grammar.definition.contains("*** Begin Patch"));
    assert!(grammar.definition.contains("*** End of File"));
    // Every other model sends the same text in the same string property.
    assert!(
        crate::runtime::tool_sampling::resolve_grammar_constrained_sampling(&spec, false)?
            .is_none()
    );
    assert_eq!(spec.input_schema["required"], json!(["input"]));
    assert_eq!(spec.input_schema["properties"]["input"]["type"], "string");
    Ok(())
}

#[test]
fn absolute_workspace_file_calls_keep_path_rules() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let base = directory.path().canonicalize()?;
    let root = base.join("workspace");
    let rules = PermissionRules::from_value(&json!({
        "ask": ["Write(notes.png)", "Edit(notes.png)", "Read(notes.png)"],
        "deny": ["Write(private/**)", "Edit(private/**)", "Read(private/**)"]
    }))?;
    let permissions = SessionPermissions::new(PermissionPreset::AskForApproval, rules, true);
    let grants = HashSet::new();
    for name in ["write", "edit", "read", "image_generate"] {
        let mut paths = vec![root.join("notes.png")];
        if name != "read" {
            paths.extend([
                root.join("nested/../../outside.txt"),
                base.join("workspace-other/notes.png"),
            ]);
        }
        for path in paths {
            let call = tool_call(name, json!({"path": path}));
            assert!(
                authorize_without_wait(&call, &root, &permissions, &grants)?.is_none(),
                "{name} {path:?} should require approval"
            );
        }
        let mut denied = vec![
            root.join("private/notes.png"),
            root.join("src/../private/notes.png"),
            PathBuf::from("src/../private/notes.png"),
        ];
        if cfg!(any(windows, target_os = "macos")) {
            let shouted = PathBuf::from(root.to_string_lossy().to_uppercase());
            denied.extend([
                PathBuf::from("Private/notes.png"),
                shouted.join("private/notes.png"),
            ]);
        }
        for path in denied {
            let call = tool_call(name, json!({"path": path}));
            assert!(
                authorize_without_wait(&call, &root, &permissions, &grants).is_err(),
                "{name} {path:?} should be denied"
            );
        }
    }
    // Other tools show what is in a file, and a patch names its files in its
    // text.
    let patch = "*** Begin Patch\n*** Delete File: src/../private/notes.txt\n*** End Patch\n";
    for call in [
        tool_call(
            "grep",
            json!({"pattern": "key", "path": "src/../private/notes.txt"}),
        ),
        tool_call(
            "lsp",
            json!({"operation": "document_symbols", "path": "src/../private/notes.txt"}),
        ),
        tool_call(APPLY_PATCH_TOOL_NAME, json!({"input": patch})),
    ] {
        assert!(
            authorize_without_wait(&call, &root, &permissions, &grants).is_err(),
            "{} src/../private/notes.txt should be denied",
            call.name
        );
    }
    Ok(())
}

/// A link is one more name for the files behind it, which no rule spells.
#[tokio::test]
async fn path_rules_follow_links_to_the_files_they_name() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = dunce::canonicalize(directory.path())?;
    for (folder, file) in [
        ("private", "key.txt"),
        ("drafts", "note.txt"),
        ("public", "readme.txt"),
    ] {
        fs::create_dir(root.join(folder))?;
        fs::write(root.join(folder).join(file), "needle\n")?;
    }
    link_directory(&root.join("private"), &root.join("denied"))?;
    link_directory(&root.join("drafts"), &root.join("asked"))?;
    let workspace = ToolWorkspace::local(&root)?;
    let rules = PermissionRules::from_value(&json!({
        "deny": ["Read(private/**)", "Write(private/**)", "Edit(private/**)"],
        "ask": ["Read(drafts/**)"],
    }))?;
    let permissions = SessionPermissions::new(PermissionPreset::FullAccess, rules, false);

    let patch = "*** Begin Patch\n*** Delete File: denied/key.txt\n*** End Patch\n";
    for call in [
        tool_call("read", json!({"path": "denied/key.txt"})),
        // Nobody was asked about the file that this opens.
        tool_call("read", json!({"path": "asked/note.txt"})),
        tool_call(
            "grep",
            json!({"pattern": "needle", "path": "denied/key.txt"}),
        ),
        tool_call("write", json!({"path": "denied/new.txt", "content": "x"})),
        tool_call(
            "edit",
            json!({"path": "denied/key.txt", "oldText": "needle", "newText": "x"}),
        ),
        tool_call(APPLY_PATCH_TOOL_NAME, json!({"input": patch})),
    ] {
        let result = run_call(&root, &workspace, &permissions, &call).await?;
        assert!(
            result.is_error && result.content.contains("permission rule"),
            "{}: {}",
            call.name,
            result.content
        );
    }
    assert_eq!(
        fs::read_to_string(root.join("private/key.txt"))?,
        "needle\n"
    );
    assert!(!root.join("private/new.txt").exists());

    // A search of the whole workspace leaves both folders out.
    let search = tool_call("grep", json!({"pattern": "needle"}));
    let result = run_call(&root, &workspace, &permissions, &search).await?;
    assert!(
        result.content.contains("public/readme.txt")
            && !result.content.contains("key.txt")
            && !result.content.contains("note.txt"),
        "{}",
        result.content
    );
    Ok(())
}

#[test]
fn writes_to_project_configuration_need_approval() -> Result<()> {
    let permissions = SessionPermissions::from_axes(
        PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
        PermissionRules::empty(),
        true,
    );
    let grants = HashSet::new();
    for path in [
        ".vanora/lsp.json",
        "@.vanora/mcp.json",
        "sub/.VANORA/agents/x.md",
    ] {
        let call = tool_call("write", json!({ "path": path }));
        assert!(
            authorize_without_wait(&call, Path::new("."), &permissions, &grants)?.is_none(),
            "{path} configures Vanora for the project"
        );
    }
    assert!(
        authorize_without_wait(
            &tool_call("write", json!({ "path": "docs/vanora.md" })),
            Path::new("."),
            &permissions,
            &grants,
        )?
        .is_some()
    );
    Ok(())
}

#[test]
fn tilde_prefixed_writes_report_an_outside_boundary() -> Result<()> {
    let mut permissions = SessionPermissions::from_axes(
        PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::OnRequest),
        PermissionRules::empty(),
        true,
    );
    let grants = HashSet::new();
    for path in ["~/x", "@~/x"] {
        let call = tool_call("write", json!({ "path": path }));
        assert!(
            authorize_without_wait(&call, Path::new("."), &permissions, &grants)?.is_none(),
            "{path} expands to the home directory, so on-request must ask before writing"
        );
    }
    assert!(
        authorize_without_wait(
            &tool_call("write", json!({ "path": "~notes.txt" })),
            Path::new("."),
            &permissions,
            &grants,
        )?
        .is_some(),
        "a `~` inside a file name is a workspace-relative file, matching the file layer"
    );
    assert!(
        authorize_without_wait(
            &tool_call("write", json!({ "path": "@.git/config", "content": "x" })),
            Path::new("."),
            &permissions,
            &grants,
        )
        .is_err(),
        "the file layer strips one leading `@`, so `@.git/config` is protected metadata"
    );

    permissions.set_axes(PermissionAxes::new(
        SandboxMode::WorkspaceWrite,
        ApprovalPolicy::Never,
    ));
    assert!(
        authorize_without_wait(
            &tool_call("write", json!({ "path": "@~/x", "content": "x" })),
            Path::new("."),
            &permissions,
            &grants,
        )
        .is_err(),
        "`never` denies a write that leaves the workspace"
    );
    Ok(())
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

    let _error = edit_file(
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
    assert_eq!(
        fs::read_to_string(outside.join("existing.txt"))?,
        "outside\n"
    );

    // The same containment through the public write path, not only the
    // resolver: a new file and an existing one under the symlinked parent.
    for path in ["link/new.txt", "link/existing.txt"] {
        write_file(
            &json!({ "path": path, "content": "escaped" }),
            &workspace,
            &cancellation,
        )
        .await
        .err()
        .unwrap_or_else(|| panic!("{path} must not write through the symlink"));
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
    fs::create_dir(root.join(".git"))?;
    fs::write(root.join(".git/config"), "SECRET=1\n")?;
    fs::write(root.join("notes.txt"), "inside\n")?;
    symlink(".git/config", root.join("evil"))?;
    symlink("notes.txt", root.join("good"))?;

    let workspace = ToolWorkspace::local(&root)?;
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    // Full access is the strictest bypass attempt: protected paths stay
    // denied whatever the axes allow.
    workspace.set_file_access(true, true);

    let Err(_error) = read_file(&json!({ "path": "evil" }), &workspace, None, &cancellation).await
    else {
        panic!("reading through a symlink to .git/config must be refused");
    };
    let Err(_error) = write_file(
        &json!({ "path": "evil", "content": "overwritten\n" }),
        &workspace,
        &cancellation,
    )
    .await
    else {
        panic!("writing through a symlink to .git/config must be refused");
    };
    let Err(_error) = edit_file(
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
        panic!("editing through a symlink to .git/config must be refused");
    };
    assert_eq!(fs::read_to_string(root.join(".git/config"))?, "SECRET=1\n");

    // The protected path itself is refused, not only the symlinked alias.
    let Err(_error) = read_file(
        &json!({ "path": ".git/config" }),
        &workspace,
        None,
        &cancellation,
    )
    .await
    else {
        panic!("reading .git/config must be refused");
    };
    let Err(_error) = write_file(
        &json!({ "path": ".git/config", "content": "overwritten\n" }),
        &workspace,
        &cancellation,
    )
    .await
    else {
        panic!("writing .git/config must be refused");
    };
    let Err(_error) = edit_file(
        &json!({
            "path": ".git/config",
            "edits": [{ "oldText": "SECRET", "newText": "public" }],
        }),
        "call-edit-protected-git",
        &workspace,
        &cancellation,
        &mut emit,
    )
    .await
    else {
        panic!("editing .git/config must be refused");
    };
    assert_eq!(fs::read_to_string(root.join(".git/config"))?, "SECRET=1\n");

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
    fs::write(root.join(".git/HEAD"), "ref: refs/heads/main\n")?;
    fs::write(root.join("notes.txt"), "visible needle\n")?;
    fs::write(root.join("dir/notes.txt"), "visible needle\n")?;
    symlink(".git/HEAD", root.join("evil"))?;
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
            &json!({ "pattern": "refs", "path": path }),
            &workspace,
            &cancellation,
        )
        .await?;
        assert!(
            !content.contains("refs"),
            "grep({path}) read a target: {content}"
        );
    }
    // An ordinary directory search still works and still skips the
    // protected files it walks past.
    let (content, _) = grep_files(
        &json!({ "pattern": "needle", "path": "." }),
        &workspace,
        &cancellation,
    )
    .await?;
    assert!(content.contains("visible needle"), "{content}");
    Ok(())
}

#[test]
fn lsp_tools_are_registered_read_only_and_parallel_safe() {
    let specs = definitions();
    for name in ["lsp", "lsp_diagnostics"] {
        assert!(
            specs.iter().any(|spec| spec.name == name),
            "{name} is not registered"
        );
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
async fn bash_rejects_explicit_wait_commands_but_allows_literal_data() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let executor = LocalToolCommandExecutor::default();
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    let permissions = test_permissions(PermissionMode::Ask);
    for command in [
        "sleep 0",
        "wait",
        "if true; then sleep 0; fi",
        "bash -lc 'command sleep 0'",
        "nice -n 5 timeout 9 sleep 0",
    ] {
        let call = tool_call("bash", json!({"command": command}));
        let error = authorize_without_wait(&call, &root, &permissions, &HashSet::new())
            .err()
            .expect("the shell tool must reject the explicit wait");
        assert!(
            format!("{error:#}").contains("Explicit waiting"),
            "{command}: {error:#}"
        );
    }
    let result = run_shell(
        &json!({"command": "command -v sleep; printf '%s' 'literal; sleep 0'"}),
        &root,
        &executor,
        None,
        &cancellation,
        "literal-wait-text",
        &mut emit,
    )
    .await?;
    assert!(!result.is_error);
    assert!(result.content.contains("literal; sleep 0"));
    Ok(())
}

#[cfg(unix)]
#[tokio::test(start_paused = true)]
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
            "command": "IFS= read -r line; printf 'kept output'; exit 7",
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
    register_process_completion(
        &mut start,
        &executor,
        Some(&queue),
        Default::default(),
        Some(Duration::from_secs(2)),
    )
    .await;
    assert!(start.content.contains(BACKGROUND_COMPLETION_GUIDANCE));
    let details = start.details.unwrap();
    assert_eq!(details["completionNotification"], true);
    let id = details["sessionId"].as_str().unwrap();
    let snapshots = executor.background_processes();
    assert_eq!(snapshots.len(), 1);
    assert_eq!(snapshots[0].session_id, id);
    assert!(snapshots[0].is_running());

    // The check-in's elapsed time is live, so match identity and estimate
    // exactly and let the elapsed field move.
    let initial = queue.next_background_input().await;
    match &initial {
        crate::runtime::BackgroundInput::ProcessCheckIn { expected_ms, .. } => {
            assert_eq!(*expected_ms, 2_000)
        }
        other => panic!("unexpected input after handoff: {other:?}"),
    }
    drop(initial);

    // A check can wait for exit and schedule the next wake-up if still running.
    let poll = run_write_stdin(
        &json!({"sessionId": id, "waitMs": 100, "expectedMs": 5_000}),
        &executor,
        Some(&queue),
        &cancellation,
        &SteeringSignal::default(),
        "process-poll-running",
        &mut emit,
    )
    .await?;
    assert!(!poll.is_error, "{}", poll.content);
    assert!(
        poll.content
            .contains("(no new output)\n\nProcess running with session ID "),
        "{}",
        poll.content
    );
    let details = poll.details.context("running check details")?;
    assert_eq!(details["completionNotification"], true);
    assert_eq!(details["nextCheckInMs"], 5_000);

    let rearm = run_write_stdin(
        &json!({"sessionId": id, "expectedMs": 10_000}),
        &executor,
        Some(&queue),
        &cancellation,
        &SteeringSignal::default(),
        "process-rearm",
        &mut emit,
    )
    .await?;
    assert_eq!(
        rearm.details.context("rearm details")?["nextCheckInMs"],
        10_000
    );
    assert!(
        tokio::time::timeout(Duration::from_secs(9), queue.next_background_input())
            .await
            .is_err(),
        "the second estimate must replace the first"
    );
    let after_rearm = queue.next_background_input().await;
    match &after_rearm {
        crate::runtime::BackgroundInput::ProcessCheckIn { session_id, .. } => {
            assert_eq!(session_id, id)
        }
        other => panic!("unexpected input after the rearm: {other:?}"),
    }
    drop(after_rearm);

    run_write_stdin(
        &json!({"sessionId": id, "expectedMs": 600_000}),
        &executor,
        Some(&queue),
        &cancellation,
        &SteeringSignal::default(),
        "process-rearm-before-exit",
        &mut emit,
    )
    .await?;
    // The 600s estimate only replaces the deadline; its check-in never
    // fires in this test because the process is released right after.

    // Release the process with the input it waits for. The write does not wait
    // for output, so the exit and its buffered output are left for the read
    // below.
    tokio::time::resume();
    run_write_stdin(
        &json!({"sessionId": id, "chars": "go\n", "yieldMs": 0}),
        &executor,
        Some(&queue),
        &cancellation,
        &SteeringSignal::default(),
        "process-write",
        &mut emit,
    )
    .await?;
    let event = queue.next_background_input().await;
    let message = event
        .into_model_input(None, |_| None)
        .context("process completion input")?
        .into_message_with_class(None)
        .pi_event_value(0)?;
    assert_eq!(message["role"], "custom");
    assert_eq!(
        message["customType"],
        crate::runtime::RUNTIME_NOTIFICATION_TYPE
    );
    let event = message["content"].as_str().context("completion text")?;
    let (_, payload) = event.split_once('\n').context("completion JSON")?;
    let payload: Value = serde_json::from_str(payload)?;
    assert_eq!(payload["sessionId"], id);
    assert_eq!(payload["exitCode"], 7);
    assert_eq!(payload["output"], "kept output");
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
        Some(&queue),
        &cancellation,
        &SteeringSignal::default(),
        "process-read",
        &mut emit,
    )
    .await?;
    assert!(read.content.contains("kept output"), "{}", read.content);
    assert!(
        read.is_error,
        "non-zero exit from background process should mark write_stdin as error"
    );
    assert_ne!(
        read.details.as_ref().unwrap()["completionNotification"],
        json!(true)
    );
    Ok(())
}

#[cfg(unix)]
#[rstest::rstest]
#[case::wait_for_exit(Some(30_000))]
#[case::rearm_after_exit(None)]
#[tokio::test]
async fn an_explicit_process_check_reports_exit_once(#[case] wait_ms: Option<u64>) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let queue = AgentQueueHandle::new_detached();
    queue.enable_background_input();
    let executor = LocalToolCommandExecutor::default();
    let cancellation = CancellationToken::new();
    let mut emit = |_| Ok(());
    let mut start = run_shell(
        &json!({"command": "IFS= read -r line; exit 7", "yieldMs": 250}),
        &root,
        &executor,
        None,
        &cancellation,
        "wait-start",
        &mut emit,
    )
    .await?;
    register_process_completion(
        &mut start,
        &executor,
        Some(&queue),
        Default::default(),
        None,
    )
    .await;
    let details = start.details.context("running process details")?;
    let id = details["sessionId"].as_str().context("process ID")?;
    let input = match wait_ms {
        Some(ms) => json!({"sessionId": id, "waitMs": ms}),
        None => json!({"sessionId": id, "expectedMs": 2_000}),
    };
    let steering = SteeringSignal::default();
    let wait = run_write_stdin(
        &input,
        &executor,
        Some(&queue),
        &cancellation,
        &steering,
        "wait-for-exit",
        &mut emit,
    );
    tokio::pin!(wait);
    if wait_ms.is_some() {
        assert!(futures_util::poll!(&mut wait).is_pending());
    }
    executor.write_session(id, b"go\n".to_vec()).await?;
    if wait_ms.is_none() {
        executor.session_ended(id).await?;
    }
    let result = wait.await?;
    assert!(result.is_error);
    assert_eq!(result.details.context("exit details")?["exitCode"], 7);

    tokio::time::pause();
    assert!(
        tokio::time::timeout(Duration::from_secs(601), queue.next_background_input())
            .await
            .is_err(),
        "the runtime must not enqueue a duplicate after a check reports exit"
    );
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn ps_lists_background_sessions_and_does_not_drain_their_output() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let workspace = ToolWorkspace::local(&root)?;
    let mcp = McpClientManager::empty(root.clone());
    let cancellation = CancellationToken::new();
    let executor: Arc<dyn ToolCommandExecutor> = Arc::new(LocalToolCommandExecutor::default());
    let permissions = test_permissions(PermissionMode::Allow);
    let run = async |name: &str, input: Value| -> Result<ToolResult> {
        let call = tool_call(name, input);
        let authorized = authorize_without_wait(&call, &root, &permissions, &HashSet::new())?
            .context("an ordinary call needs no approval")?;
        Ok(execute_parallel_tool(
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
        .await)
    };
    let empty = run("ps", json!({})).await?;
    assert!(!empty.is_error, "{}", empty.content);
    assert!(
        empty.content.contains("No background shell processes"),
        "{}",
        empty.content
    );

    let started = run(
        "bash",
        json!({"command": "IFS= read -r line; printf 'kept output'; exit 7", "yieldMs": 250}),
    )
    .await?;
    let id = started.details.as_ref().context("start details")?["sessionId"]
        .as_str()
        .context("running session ID")?
        .to_owned();

    let running = run("ps", json!({})).await?;
    assert!(!running.is_error, "{}", running.content);
    assert!(running.content.contains(&id), "{}", running.content);
    assert!(running.content.contains("running"), "{}", running.content);
    assert!(running.content.contains("IFS= read"), "{}", running.content);
    assert_eq!(
        running.codemode_value.as_ref().unwrap()["running"],
        json!(1)
    );
    assert_eq!(running.codemode_value.as_ref().unwrap()["exited"], json!(0));

    let mut read = run(
        "write_stdin",
        json!({"sessionId": id, "chars": "go\n", "yieldMs": 0}),
    )
    .await?;
    let mut output = read.content.clone();
    while read
        .details
        .as_ref()
        .and_then(|details| details["status"].as_str())
        == Some("running")
    {
        read = run("write_stdin", json!({"sessionId": id, "yieldMs": 30000})).await?;
        output.push_str(&read.content);
    }
    assert!(output.contains("kept output"), "{output}");
    assert!(read.is_error, "{}", read.content);

    let exited = run("ps", json!({})).await?;
    assert!(!exited.is_error, "{}", exited.content);
    assert!(exited.content.contains(&id), "{}", exited.content);
    assert!(
        exited.content.contains("exited (code 7)"),
        "{}",
        exited.content
    );
    assert_eq!(exited.codemode_value.as_ref().unwrap()["running"], json!(0));
    assert_eq!(exited.codemode_value.as_ref().unwrap()["exited"], json!(1));
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn steering_releases_stdin_reads_without_replaying_input() -> Result<()> {
    use crate::runtime::queue::QueueRunState;
    use crate::runtime::tool_command::{SandboxPermissions, ToolCommandSessionStart};
    use crate::runtime::{
        ToolCommandFuture, ToolCommandOutput, ToolCommandRequest, ToolCommandSessionSnapshot,
    };

    // A pipe write can itself suspend. Report the read wait separately so the
    // test doesn't mistake a pending write for a blocked output read.
    #[derive(Default)]
    struct ObservedSession {
        local: LocalToolCommandExecutor,
        reading: tokio::sync::Notify,
    }

    impl ToolCommandExecutor for ObservedSession {
        fn execute(&self, request: ToolCommandRequest) -> ToolCommandFuture<'_, ToolCommandOutput> {
            self.local.execute(request)
        }

        fn write_session<'a>(
            &'a self,
            id: &'a str,
            input: Vec<u8>,
        ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
            self.local.write_session(id, input)
        }

        fn read_session<'a>(
            &'a self,
            id: &'a str,
            wait: Duration,
        ) -> ToolCommandFuture<'a, ToolCommandSessionSnapshot> {
            Box::pin(async move {
                if !wait.is_zero() {
                    self.reading.notify_one();
                }
                self.local.read_session(id, wait).await
            })
        }

        fn has_completion_watcher(&self, id: &str) -> bool {
            self.local.has_completion_watcher(id)
        }
    }

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let observed = Arc::new(ObservedSession::default());
    let executor: Arc<dyn ToolCommandExecutor> = observed.clone();
    let queue = AgentQueueHandle::new_detached();
    queue.enable_background_input();
    let cancellation = CancellationToken::new();
    let _run = queue.start(QueueRunState::Prompt, cancellation.clone())?;
    let workspace = ToolWorkspace::local(root)?;
    let mcp = McpClientManager::empty(root.to_owned());
    let permissions = test_permissions(PermissionMode::Allow);
    // The child only replies after two lines. A duplicated first line changes
    // its answer, even if the second write also succeeds.
    let id = observed
        .local
        .start_session(ToolCommandSessionStart {
            command: "IFS= read -r a; IFS= read -r b; printf '%s/%s' \"$a\" \"$b\"".into(),
            working_directory: executor.working_directory(root).await?,
            initial_wait: Duration::ZERO,
            timeout: None,
            tty: false,
            sandbox_permissions: SandboxPermissions::UseDefault,
        })
        .await?
        .id;
    observed.local.mark_session_backgrounded(&id);
    assert!(
        observed
            .local
            .watch_session_completion(
                &id,
                ToolCommandCompletion {
                    target: queue.background_sender().unwrap(),
                    failure_note: Default::default(),
                    expected_wait: None,
                }
            )
            .await?
    );
    for chars in ["first\n", ""] {
        let steering = AgentQueueHandle::watch_steering(Some(&queue));
        let call = tool_call(
            "write_stdin",
            json!({"sessionId":id,"chars":chars,"yieldMs":30000}),
        );
        let authorized =
            authorize_without_wait(&call, root, &permissions, &HashSet::new())?.unwrap();
        let mut emit = |_| Ok(());
        let wait = execute_parallel_tool(
            authorized.with_output_steering(&steering),
            root,
            &workspace,
            &executor,
            None,
            Some(&queue),
            &mcp,
            &cancellation,
            None,
            &mut emit,
        );
        tokio::pin!(wait);
        tokio::select! {
            biased;
            result = &mut wait => panic!("expected a blocked output read: {}", result.content),
            () = observed.reading.notified() => {}
        }
        queue.steer("Respond now");
        let std::task::Poll::Ready(result) = futures_util::poll!(&mut wait) else {
            panic!("write_stdin still needs process output after steering");
        };
        assert!(!result.is_error, "{}", result.content);
        let details = result.details.unwrap();
        assert_eq!(details["sessionId"], id);
        assert_eq!(details["status"], "running");
    }
    executor.write_session(&id, b"second\n".to_vec()).await?;
    let crate::runtime::BackgroundInput::ProcessCompleted {
        output, exit_code, ..
    } = queue.next_background_input().await
    else {
        panic!("expected a process completion");
    };
    assert_eq!(exit_code, Some(0));
    assert_eq!(output, "first/second");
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
            "command": "IFS= read -r line; printf 'received: %s' \"$line\"; IFS= read -r line",
            "yieldMs": 250,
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
        &json!({"sessionId": session_id, "chars": "fixture input\n", "yieldMs": 5000}),
        &executor,
        None,
        &cancellation,
        &SteeringSignal::default(),
        "write-test-input",
        &mut emit,
    )
    .await?;
    assert!(!received.is_error);
    assert!(
        received.content.contains("received: fixture input"),
        "{}",
        received.content
    );

    let ended = run_write_stdin(
        &json!({"terminate": true, "sessionId": session_id}),
        &executor,
        None,
        &cancellation,
        &SteeringSignal::default(),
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

    // A backgrounded session can be stopped via stop_background_session.
    let bg = run_shell(
        &json!({"command": "printf 'started\\n'; IFS= read -r line", "yieldMs": 250}),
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
    // Wait for the session to exit instead of polling its snapshots.
    executor.settle_sessions().await?;
    assert!(!executor.stop_background_session(&id)?);
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn command_start_and_output_poll_use_bounded_waits() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let executor = LocalToolCommandExecutor::default();
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    run_shell(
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

    let start = run_shell(
        &json!({"command": "IFS= read -r line", "yieldMs": 250}),
        &root,
        &executor,
        None,
        &cancellation,
        "call-process-long-read-wait",
        &mut emit,
    )
    .await?;
    let session_id = process_session_id(&start.content);
    let read = run_write_stdin(
        &json!({"sessionId": session_id, "yieldMs": 250}),
        &executor,
        None,
        &cancellation,
        &SteeringSignal::default(),
        "call-process-short-read",
        &mut emit,
    )
    .await?;
    let details = read.details.context("poll results carry details")?;
    assert_eq!(details["status"], json!("running"));
    assert_eq!(details["exitCode"], Value::Null);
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
    assert_eq!(
        details
            .as_ref()
            .and_then(|details| details["linesSkipped"].as_u64()),
        Some(1)
    );
    Ok(())
}

/// One entry that cannot be read must not hide the matches in all the others.
#[tokio::test]
async fn a_search_goes_on_past_what_it_cannot_read() -> Result<()> {
    let directory = tempfile::tempdir()?;
    // The brace is never closed. The walk reports a pattern like this as an
    // error when the ignore file is above the folder that is searched.
    fs::write(directory.path().join(".gitignore"), "broken{\n")?;
    let root = directory.path().join("workspace");
    let (closed, locked) = (root.join("closed"), root.join("locked.txt"));
    fs::create_dir_all(&closed)?;
    fs::write(root.join("open.txt"), "needle\n")?;
    fs::write(&locked, "needle\n")?;
    #[cfg(unix)]
    let set_mode = |mode| {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&locked, fs::Permissions::from_mode(mode))?;
        fs::set_permissions(&closed, fs::Permissions::from_mode(mode))
    };
    #[cfg(unix)]
    set_mode(0)?;
    #[cfg(windows)]
    let _exclusive = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked)?
    };
    // An administrator can read all of it, and nothing is left out then.
    let skipped = [
        fs::File::open(&locked).is_err(),
        fs::read_dir(&closed).is_err(),
    ];

    let workspace = ToolWorkspace::local(&root)?;
    let cancellation = CancellationToken::new();
    let matches = grep_files(&json!({"pattern": "needle"}), &workspace, &cancellation).await;
    let found = find_files(&json!({"pattern": "*.txt"}), &workspace, &cancellation).await;
    #[cfg(unix)]
    set_mode(0o700)?;

    let (matches, _) = matches?;
    assert!(matches.contains("open.txt"), "{matches}");
    let count = skipped.iter().filter(|skipped| **skipped).count();
    assert_eq!(
        matches.contains(&format!("{count} file(s)")),
        count > 0,
        "{matches}"
    );
    let found = found?;
    assert!(
        found.contains("open.txt") && found.contains("locked.txt"),
        "{found}"
    );
    Ok(())
}

/// Models copy a search result into the next call, which resolves it from the
/// working directory and not from the folder that was searched.
#[tokio::test]
async fn search_results_can_be_passed_to_read() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let base = dunce::canonicalize(directory.path())?;
    let root = base.join("workspace");
    let library = base.join("library");
    let outside_file = library.join("nested").join("lib.rs");
    for file in [
        root.join("crates/app-core/src/runtime/tools/read.rs"),
        root.join("@types/index.rs"),
        outside_file.clone(),
    ] {
        fs::create_dir_all(file.parent().context("fixture parent")?)?;
        fs::write(file, "needle\n")?;
    }
    let workspace = ToolWorkspace::local(&root)?;
    workspace.set_file_access(true, false);
    let cancellation = CancellationToken::new();

    let library = library.to_string_lossy();
    let outside_file = outside_file.to_string_lossy();
    for (folder, glob, expected) in [
        (
            "crates/app-core/src/runtime",
            "tools/*.rs",
            "crates/app-core/src/runtime/tools/read.rs",
        ),
        // `read` strips a leading `@`, so the name needs an explicit `./`.
        (".", "@types/*.rs", "./@types/index.rs"),
        (&library, "nested/*.rs", &outside_file),
    ] {
        let found = find_files(
            &json!({"pattern": glob, "path": folder}),
            &workspace,
            &cancellation,
        )
        .await?;
        assert_eq!(found, expected);
        let read = read_file(&json!({"path": found}), &workspace, None, &cancellation).await?;
        assert_eq!(read.content, "needle\n");

        for input in [
            json!({"pattern": "needle", "path": folder, "glob": glob}),
            json!({"pattern": "needle", "path": expected}),
        ] {
            let (matches, _) = grep_files(&input, &workspace, &cancellation).await?;
            assert_eq!(matches, format!("{expected}:1: needle"), "{input}");
        }
    }
    Ok(())
}

/// An error that only repeats the path makes the model guess again.
#[rstest]
#[case::dropped_folders("tools/read.rs", "crates/app/src/tools/read.rs")]
#[case::misspelled_file("crates/app/src/tools/raed.rs", "crates/app/src/tools/read.rs")]
#[case::misspelled_folder("crate/app/src/tools/read.rs", "crates/app/src/tools/read.rs")]
#[case::unknown_name(
    "crates/app/src/missing.txt",
    "Deepest readable folder: crates/app/src"
)]
#[tokio::test]
async fn a_missing_path_error_leads_to_what_exists(
    #[case] path: &str,
    #[case] expected: &str,
) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = dunce::canonicalize(directory.path())?;
    fs::create_dir_all(root.join("crates/app/src/tools"))?;
    fs::write(root.join("crates/app/src/tools/read.rs"), "x")?;
    let workspace = ToolWorkspace::local(&root)?;
    let permissions = test_permissions(PermissionMode::Ask);
    let resolved = path
        .split('/')
        .fold(root.clone(), |path, component| path.join(component));

    // An edit resolves its path for writing, so it reaches the explanation on
    // a different route than the tools that only read.
    for call in [
        tool_call("read", json!({"path": path})),
        tool_call(
            "edit",
            json!({"path": path, "oldText": "x", "newText": "y"}),
        ),
    ] {
        let result = run_call(&root, &workspace, &permissions, &call).await?;
        let error = result.content;
        assert!(result.is_error && error.contains(expected), "{error}");
        assert!(error.contains(&*resolved.to_string_lossy()), "{error}");
    }
    Ok(())
}

/// A close match invites a `read` of it, so one that the session's rules deny
/// must leave the error as it is without that file. The denied files are better
/// matches than the readable one, which therefore only stays when they are left
/// out before the matches are ranked. Its rule asks, which is not a refusal.
#[rstest]
#[case::read("read", json!({}))]
#[case::edit("edit", json!({"oldText": "x", "newText": "y"}))]
#[case::ls("ls", json!({}))]
#[case::grep("grep", json!({"pattern": "x"}))]
#[case::find("find", json!({"pattern": "*"}))]
#[tokio::test]
async fn a_missing_path_error_ignores_files_that_read_rules_deny(
    #[case] tool: &str,
    #[case] mut input: Value,
) -> Result<()> {
    let directory = tempfile::tempdir()?;
    let root = dunce::canonicalize(directory.path())?;
    for folder in ["docs", "secrets"] {
        fs::create_dir(root.join(folder))?;
    }
    fs::write(root.join("docs/keys.txt"), "x")?;
    let workspace = ToolWorkspace::local(&root)?;
    let rules = PermissionRules::from_value(&json!({
        "deny": ["Read(secrets/**)"],
        "ask": ["Read(docs/**)"],
    }))?;
    let permissions = SessionPermissions::new(PermissionPreset::AskForApproval, rules, true);

    let mut messages = Vec::new();
    for denied_files_exist in [false, true] {
        if denied_files_exist {
            fs::create_dir(root.join("secrets/tools"))?;
            fs::write(root.join("secrets/tools/keys.txt"), "x")?;
            fs::write(root.join("secrets/keys.txt"), "x")?;
        }
        let mut errors = Vec::new();
        for path in ["tools/keys.txt", "secret/keys.txt"] {
            input["path"] = json!(path);
            let call = tool_call(tool, input.clone());
            let result = run_call(&root, &workspace, &permissions, &call).await?;
            assert!(
                result.is_error && result.content.contains("docs/keys.txt"),
                "{}",
                result.content
            );
            errors.push(result.content);
        }
        // Only `read` and `grep` are refused outright below the denied folder.
        // The other tools name the deepest folder, which stops above a denied
        // one.
        if !matches!(tool, "read" | "grep") {
            input["path"] = json!("secrets/tools/missing.txt");
            let call = tool_call(tool, input.clone());
            let result = run_call(&root, &workspace, &permissions, &call).await?;
            errors.push(result.content);
        }
        messages.push(errors);
    }
    assert_eq!(messages[0], messages[1]);
    Ok(())
}

/// Each tool has to say which kind of entry it was given, because the
/// operating system reports the mistake as a permission problem on Windows.
#[tokio::test]
async fn a_path_of_the_wrong_kind_names_the_tool_that_accepts_it() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let file = directory.path().join("file.txt");
    fs::write(&file, "x")?;
    fs::create_dir_all(directory.path().join("src/tools"))?;
    let file = dunce::canonicalize(&file)?.display().to_string();
    let workspace = ToolWorkspace::local(directory.path())?;
    let cancellation = CancellationToken::new();

    let list = list_directory(&json!({"path": "file.txt"}), &workspace, &cancellation).await;
    let find = find_files(
        &json!({"path": "file.txt", "pattern": "*"}),
        &workspace,
        &cancellation,
    )
    .await;
    for error in [list.err(), find.err()] {
        let error = error.context("a file is not a folder")?.to_string();
        assert!(error.contains(&file) && error.contains("read"), "{error}");
    }
    let root = dunce::canonicalize(directory.path())?;
    let call = tool_call("read", json!({"path": "file.txt/section"}));
    let permissions = test_permissions(PermissionMode::Ask);
    let below = run_call(&root, &workspace, &permissions, &call)
        .await?
        .content;
    assert!(below.contains("file.txt is a file"), "{below}");

    let read = read_file(
        &json!({"path": "src/tools"}),
        &workspace,
        None,
        &cancellation,
    )
    .await;
    let edit = edit_file(
        &json!({"path": "src/tools", "oldText": "x", "newText": "y"}),
        "call-edit-directory",
        &workspace,
        &cancellation,
        &mut |_| Ok(()),
    )
    .await;
    for error in [read.err(), edit.err()] {
        let error = error.context("a folder is not a file")?.to_string();
        assert!(
            error.contains("src/tools is a directory") && error.contains("ls"),
            "{error}"
        );
    }
    Ok(())
}

#[tokio::test]
async fn single_edit_no_change_matches_pi_message() -> Result<()> {
    let directory = tempfile::tempdir()?;
    fs::write(directory.path().join("file.txt"), "hello\n")?;
    let workspace = ToolWorkspace::local(directory.path())?;
    let cancellation = CancellationToken::new();
    let mut emit = |_event: AgentEvent| Ok(());
    edit_file(
        &json!({"path": "file.txt", "oldText": "hello", "newText": "hello"}),
        "call-edit",
        &workspace,
        &cancellation,
        &mut emit,
    )
    .await
    .err()
    .context("an identical replacement must not report success")?;
    Ok(())
}

fn test_permissions(mode: PermissionMode) -> SessionPermissions {
    SessionPermissions::from_axes(
        crate::runtime::legacy_permission_preset(mode).axes(),
        PermissionRules::empty(),
        false,
    )
}

#[tokio::test]
async fn plan_mode_allows_reads_and_exit_but_denies_mutation() {
    let mut permissions = SessionPermissions::new(
        crate::runtime::permissions::PermissionPreset::AskForApproval,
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
        assert!(
            authorize(
                &tool_call(
                    name,
                    if name == "bash" {
                        json!({"command":"true"})
                    } else {
                        json!({"path":"src/main.rs"})
                    }
                ),
                Path::new("."),
                &mut plan_permissions,
                None,
                &mut HashSet::new(),
                &CancellationToken::new(),
                None,
            )
            .await
            .is_err(),
            "{name} was authorized in plan mode"
        );
    }
}

#[test]
fn goal_actions_require_a_persisted_session() {
    let mut goal = GoalState::default();
    goal.policy.persisted = false;
    execute_goal_action(
        &mut goal,
        &json!({"action": "set", "title": "Ephemeral work"}),
    )
    .expect_err("an ephemeral session cannot persist a goal");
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
            assert!(
                authorize(
                    &tool_call(
                        name,
                        if name == "bash" {
                            json!({"command":"true"})
                        } else {
                            json!({})
                        }
                    ),
                    Path::new("."),
                    &mut permissions,
                    None,
                    &mut HashSet::new(),
                    &CancellationToken::new(),
                    None,
                )
                .await
                .is_err(),
                "{name} was authorized in {mode} mode without a frontend"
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
    let unavailable = authorize(
        &call,
        Path::new("."),
        &mut permissions,
        None,
        &mut HashSet::new(),
        &CancellationToken::new(),
        None,
    )
    .await
    .err()
    .expect("escalation ran without an approval");
    assert!(unavailable.to_string().contains("capability_unavailable"));

    let (client, mut receiver) = InteractionClient::channel();
    let mut grants = HashSet::new();
    let root = Path::new(".");
    let cancellation = CancellationToken::new();
    let mut missing = call.clone();
    missing
        .input
        .as_object_mut()
        .unwrap()
        .remove("justification");
    let error = tokio::select! {
        result = authorize(&missing, root, &mut permissions, Some(&client), &mut grants, &cancellation, None) => {
            result.err().expect("missing justification was authorized")
        }
        _ = receiver.recv() => panic!("missing justification triggered approval"),
    };
    assert!(format!("{error:#}").contains("justification"));
    for (field, value) in [
        ("justification", json!(" \t")),
        ("justification", json!(false)),
        ("command", json!(" ")),
        ("sandboxPermissions", json!(42)),
        ("additionalPermission", json!({})),
        (
            "additionalPermissions",
            json!({"network":{"domains":["example.com"]}}),
        ),
        ("timeout", json!(0)),
        ("yieldMs", json!(249)),
        ("tty", json!([])),
        ("desktopSessionId", json!("")),
        ("prefixRule", json!(["cat", 1])),
    ] {
        let mut invalid = call.clone();
        invalid.input[field] = value;
        let error = authorize_without_wait(&invalid, root, &permissions, &grants)
            .err()
            .expect("invalid call reached approval or execution");
        let message = format!("{error:#}");
        assert!(
            message.contains("invalid_request") && message.contains(field),
            "{message}"
        );
    }
    assert!(matches!(
        authorize_without_wait(&call, root, &permissions, &grants),
        Ok(None)
    ));
    let responder = tokio::spawn(async move {
        let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
            panic!("expected an escalation permission request");
        };
        request
            .respond(InteractionResponse::Permission(
                PermissionDecision::AllowSession,
            ))
            .unwrap();
    });
    authorize(
        &call,
        root,
        &mut permissions,
        Some(&client),
        &mut grants,
        &cancellation,
        None,
    )
    .await
    .expect("approved escalation must run");
    responder.await.unwrap();
    assert!(authorize_without_wait(&missing, root, &permissions, &grants).is_err());
    assert!(matches!(
        authorize_without_wait(&call, root, &permissions, &grants),
        Ok(Some(_))
    ));
}

#[tokio::test]
async fn additional_sandbox_permissions_are_rejected_before_execution() {
    let permissions = test_permissions(PermissionMode::Allow);
    let scoped = json!({
        "command":"echo test", "sandboxPermissions":"with_additional_permissions",
        "justification":"Contact the test service",
        "additionalPermissions":{"network":{"domains":["example.com"]}}
    });
    for (field, value, location) in [
        ("justification", json!(" "), "justification"),
        ("desktopSessionId", json!("test"), "desktopSessionId"),
        ("prefixRule", json!(["echo", "test"]), "prefixRule"),
        (
            "additionalPermissions",
            json!({"fileSystem":{"readRoots":"/tmp"}}),
            "fileSystem.readRoots",
        ),
        (
            "additionalPermissions",
            json!({"network":{"domains":[false]}}),
            "network.domains[0]",
        ),
    ] {
        let mut input = scoped.clone();
        input[field] = value;
        let error = authorize_without_wait(
            &tool_call("bash", input),
            Path::new("."),
            &permissions,
            &HashSet::new(),
        )
        .err()
        .expect("invalid request reached policy or approval");
        let message = format!("{error:#}");
        assert!(
            message.contains("invalid_request") && message.contains(location),
            "{message}"
        );
    }
    for (name, input) in [
        ("bash", scoped),
        (
            "write_stdin",
            json!({"sessionId":"command-1","additionalPermissions":{"network":{"domains":["example.com"]}}}),
        ),
        (
            "write_stdin",
            json!({
                "sessionId": "command-1",
                "sandboxPermissions": "with_additional_permissions"
            }),
        ),
    ] {
        let mut permissions = test_permissions(PermissionMode::Allow);
        assert!(
            authorize(
                &tool_call(name, input),
                Path::new("."),
                &mut permissions,
                None,
                &mut HashSet::new(),
                &CancellationToken::new(),
                None,
            )
            .await
            .is_err(),
            "{name} ran with unsupported additional sandbox permissions"
        );
    }
}

#[tokio::test]
async fn unknown_tools_are_side_effecting_under_ask() {
    let mut allowed = HashSet::new();
    let mut permissions = test_permissions(PermissionMode::Ask);
    assert!(
        authorize(
            &tool_call("future_tool", json!({})),
            Path::new("."),
            &mut permissions,
            None,
            &mut allowed,
            &CancellationToken::new(),
            None,
        )
        .await
        .is_err(),
        "unknown tool was authorized without prompting"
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
    let mut malformed = similar.clone();
    malformed.input["timeout"] = json!(-1);
    assert!(authorize_without_wait(&malformed, Path::new("."), &permissions, &allowed).is_err());
    for different in [
        tool_call("bash", json!({"command": "cargo test; echo done"})),
        tool_call("bash", json!({"command": "cargo test \t$package"})),
        tool_call(
            "bash",
            json!({"command": "cargo test --locked", "sandboxPermissions": "require_escalated",
                "justification": "test outside the sandbox"}),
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
    let (client, mut receiver) = InteractionClient::channel();
    let approve = async {
        let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
            panic!("expected an explicit rule approval");
        };
        assert!(
            request
                .validate_response(&InteractionResponse::Permission(
                    PermissionDecision::AllowSession
                ))
                .is_err()
        );
        request
            .respond(InteractionResponse::Permission(
                PermissionDecision::AllowOnce,
            ))
            .unwrap();
    };
    let (result, ()) = tokio::join!(
        authorize(
            &similar,
            Path::new("."),
            &mut permissions,
            Some(&client),
            &mut allowed,
            &cancellation,
            None
        ),
        approve
    );
    result.unwrap();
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
        authorize(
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
    }
}

#[tokio::test]
async fn permission_grant_exact_binds_working_directory_and_execution_boundary() {
    let mut permissions = test_permissions(PermissionMode::Ask);
    let call = tool_call("bash", json!({"command": "echo approved"}));
    let mut allowed = HashSet::new();
    let cancellation = CancellationToken::new();
    // The first approval grants this exact call for the rest of the session.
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
    authorize(
        &call,
        Path::new("workspace"),
        &mut permissions,
        Some(&client),
        &mut allowed,
        &cancellation,
        None,
    )
    .await
    .unwrap();
    responder.await.unwrap();
    assert_eq!(allowed.len(), 1);
    // The same command in the same directory no longer asks.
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

    // A different directory, an escalated call, and a tty call each need their
    // own approval.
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
        approval.await.err().expect("stale approval was accepted");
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

// A command can outlive the call that started it. Its failure then shows up
// in a later read, in the completion notification, or in both.
#[tokio::test]
async fn a_background_command_explains_its_failure_in_one_report() -> Result<()> {
    use crate::runtime::tool_command::test_support::ReportedSandbox;
    use crate::runtime::tool_shell::{ToolShellKind, tool_shell};

    let directory = tempfile::tempdir()?;
    let root = directory.path().canonicalize()?;
    let workspace = ToolWorkspace::local(&root)?;
    let mcp = McpClientManager::empty(root.clone());
    let cancellation = CancellationToken::new();
    let executor: Arc<dyn ToolCommandExecutor> =
        Arc::new(ReportedSandbox::new(SandboxMode::WorkspaceWrite));
    let permissions = SessionPermissions::new(
        PermissionPreset::AskForApproval,
        PermissionRules::empty(),
        true,
    );
    let queue = AgentQueueHandle::new_detached();
    queue.enable_background_input();
    let command = match tool_shell().kind() {
        ToolShellKind::WindowsPowerShell => "[Console]::ReadLine(); exit 7",
        _ => "IFS= read -r line; exit 7",
    };
    let run = async |name: &str, input: Value, queue: Option<&AgentQueueHandle>| {
        let call = tool_call(name, input);
        let authorized = authorize_without_wait(&call, &root, &permissions, &HashSet::new())?
            .context("an ordinary sandboxed call needs no approval")?;
        anyhow::Ok(
            execute_parallel_tool(
                authorized,
                &root,
                &workspace,
                &executor,
                None,
                queue,
                &mcp,
                &cancellation,
                None,
                &mut |_| Ok(()),
            )
            .await,
        )
    };
    let notes = |result: &ToolResult| {
        assert!(!result.content.contains("network offline"));
        let blocks = serde_json::to_string(&result.content_blocks).unwrap();
        blocks.matches("network offline").count()
    };
    for notified in [false, true] {
        let started = run(
            "bash",
            json!({"command":command, "yieldMs":250}),
            notified.then_some(&queue),
        )
        .await?;
        assert_eq!(notes(&started), 0);
        let details = started.details.context("running session")?;
        let id = details["sessionId"].as_str().context("session ID")?;
        let explained = if notified {
            executor.write_session(id, b"go\n".to_vec()).await?;
            let input = queue
                .next_background_input()
                .await
                .into_model_input(None, |_| None)
                .context("completion input")?;
            input.text.matches("network offline").count()
        } else {
            let mut read =
                run("write_stdin", json!({"sessionId":id, "chars":"go\n"}), None).await?;
            while read.details.as_ref().unwrap()["status"] == "running" {
                read = run(
                    "write_stdin",
                    json!({"sessionId":id, "yieldMs":30000}),
                    None,
                )
                .await?;
            }
            assert_eq!(read.details.as_ref().unwrap()["exitCode"], 7);
            notes(&read)
        };
        assert_eq!(explained, 1, "notified: {notified}");
        let again = run("write_stdin", json!({"sessionId":id}), None).await?;
        assert!(again.is_error, "{}", again.content);
        assert_eq!(notes(&again), 0, "notified: {notified}");
    }
    // A command that cannot start, here for lack of its directory, has no
    // exit to report, so the failed call explains it.
    directory.close()?;
    let unstarted = run("bash", json!({"command":"echo never"}), None).await?;
    assert!(unstarted.is_error, "{}", unstarted.content);
    assert_eq!(notes(&unstarted), 1, "{}", unstarted.content);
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

    // Entering plan mode (ReadOnly) turns the prior WorkspaceWrite session into OutsideSandbox (denied in plan).
    permissions.enter_plan();
    assert!(
        authorize_without_wait(&write_stdin, Path::new("."), &permissions, &HashSet::new())
            .is_err()
    );
    // A session spawned under ReadOnly remains InsideSandbox in plan mode.
    let ro_stdin = tool_call(
        "write_stdin",
        json!({"sessionId": "sbx-ro", "chars": "ls\n"}),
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
    let mut codemode_store = crate::runtime::codemode::CodeModeStore::default();
    let mut workflows = crate::runtime::workflow::WorkflowRegistry::default();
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
        request_options: crate::runtime::ProviderRequestOptions::default(),
        provider_overrides: Default::default(),
        codemode_mode: crate::runtime::CodeModeMode::On,
        codemode_inline_budget: None,
        tool_execution_mode: crate::runtime::ToolExecutionMode::Sequential,
        system_prompt: String::new(),
        origin: None,
        team: Default::default(),
        lifecycle: Default::default(),
    };
    let mut allowed = HashSet::new();
    let mut started_at = None;
    let denied = execute(ToolExecuteContext {
        input_schema: None,
        call: &tool_call("host_tasks", json!({"operation": "discover"})),
        root: &root,
        workspace: &workspace,
        command_executor: &executor,
        desktop: None,
        codex_clock: false,
        permissions: &mut denied_perms,
        reviewer: None,
        interaction: Some(&client),
        queue: None,
        steering: &Default::default(),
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
        multi_user_mode: crate::runtime::multi_user::SuperAgentTurnMode::SingleUser,
    })
    .await;
    assert!(denied.is_error);

    // ReadOnly mode denies host_tasks delegate even when plan mode is inactive.
    let mut ro_perms =
        SessionPermissions::new(PermissionPreset::ReadOnly, PermissionRules::empty(), true);
    let ro_denied = execute(ToolExecuteContext {
        input_schema: None,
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
        codex_clock: false,
        permissions: &mut ro_perms,
        reviewer: None,
        interaction: Some(&client),
        queue: None,
        steering: &Default::default(),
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
        multi_user_mode: crate::runtime::multi_user::SuperAgentTurnMode::SingleUser,
    })
    .await;
    assert!(ro_denied.is_error);
    drop(client);
    assert!(receiver.recv().await.is_none());
    Ok(())
}
