//! Sandbox configuration and recovery tests for session startup.

use super::*;
use crate::runtime::permissions::{
    Boundary, DecisionAction, PermissionCall, PermissionPreset, decide,
};
use crate::runtime::tool_command::{
    CommandConfinement, SandboxPermissions, ToolCommandFuture, ToolCommandOutput,
    ToolCommandRequest, ToolCommandSessionStart,
};
use crate::runtime::tool_fs::ToolPath;

const WORKSPACE_WRITE: CommandSandboxSettings = CommandSandboxSettings {
    mode: SandboxMode::WorkspaceWrite,
    network_access: false,
};

fn config_from_json(json: &str, workspace: &Path) -> anyhow::Result<SandboxExecutorConfig> {
    Ok(SandboxExecutorConfig {
        managed_checkout: None,
        workspace_root: workspace.to_path_buf(),
        settings: serde_json::from_str(json).context("invalid sandbox settings")?,
        session_network: None,
        settings_file: workspace.join("sandbox.json"),
        workspace_trusted: true,
        git_safe_directories: Vec::new(),
        project_environment: Vec::new(),
    })
}

fn config_from_file(workspace: &Path, path: &Path) -> anyhow::Result<SandboxExecutorConfig> {
    let mut config = config_from_json(&std::fs::read_to_string(path)?, workspace)?;
    config.settings_file = path.to_owned();
    Ok(config)
}

#[tokio::test]
async fn invalid_settings_or_failed_sandbox_startup_refuse_commands() {
    let workspace = tempfile::tempdir().unwrap();
    // Force startup failures without depending on the installed runtime.
    let invalid_root = Path::new("relative");
    let invalid_root_error = "sandbox workspace must be an absolute path";
    for (config, cause) in [
        (
            config_from_json(r#"{"network":null}"#, workspace.path()),
            "invalid sandbox settings",
        ),
        (
            config_from_json(
                r#"{"enabled":false,"network":{"mode":"proxy-only"}}"#,
                workspace.path(),
            ),
            "conflicts with a restricted `network.mode`",
        ),
        (config_from_json("{}", invalid_root), invalid_root_error),
        (
            config_from_json(r#"{"network":{"mode":"offline"}}"#, invalid_root),
            invalid_root_error,
        ),
        (
            config_from_json(r#"{"network":{"mode":"unrestricted"}}"#, invalid_root),
            invalid_root_error,
        ),
        (
            config_from_json(r#"{"toolRoots":["relative"]}"#, workspace.path()),
            "invalid_request",
        ),
    ] {
        let executor = command_executor_from_config(config, WORKSPACE_WRITE);
        assert!(executor.awaits_sandbox());
        let reason = executor.sandbox_refusal().expect("blocked executor");
        assert!(reason.contains("refusing unconfined commands"), "{reason}");
        assert!(reason.contains(cause), "{reason}");
        let working_directory = ToolPath::new(workspace.path().to_string_lossy().into_owned());
        let command = "echo should-not-run > sentinel";
        for sandbox_permissions in [
            SandboxPermissions::UseDefault,
            SandboxPermissions::RequireEscalated,
        ] {
            let execute_error = executor
                .execute(ToolCommandRequest {
                    command: command.into(),
                    working_directory: working_directory.clone(),
                    timeout: None,
                    sandbox_permissions: sandbox_permissions.clone(),
                })
                .await
                .expect_err("a failed sandbox must not run commands");
            let start_error = executor
                .start_session(ToolCommandSessionStart {
                    command: command.into(),
                    working_directory: working_directory.clone(),
                    initial_wait: std::time::Duration::ZERO,
                    timeout: None,
                    tty: false,
                    sandbox_permissions,
                })
                .await
                .expect_err("a failed sandbox must not start a command session");
            assert_eq!(execute_error.to_string(), reason);
            assert_eq!(start_error.to_string(), reason);
            assert!(!workspace.path().join("sentinel").exists());
        }
    }
}

fn private_settings_fixture() -> anyhow::Result<tempfile::TempDir> {
    let dir = tempfile::tempdir()?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(dir)
}

#[tokio::test]
async fn explicitly_disabled_sandbox_runs_local_commands() {
    let dir = private_settings_fixture().unwrap();
    let settings_file = dir.path().join("sandbox.json");
    let workspace = dir.path().join("workspace");
    std::fs::write(&settings_file, r#"{"enabled":false}"#).unwrap();
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&settings_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    std::fs::create_dir(&workspace).unwrap();
    let executor = command_executor_from_config(
        config_from_file(&workspace, &settings_file),
        WORKSPACE_WRITE,
    );
    assert_eq!(executor.confinement(), CommandConfinement::Unconfined);
    assert!(executor.sandbox_refusal().is_none());
    assert!(executor.take_sandbox_notice().is_none());
    assert!(!executor.awaits_sandbox());
    let output = executor
        .execute(ToolCommandRequest {
            command: "echo local".into(),
            working_directory: ToolPath::new(workspace.to_string_lossy().into_owned()),
            timeout: None,
            sandbox_permissions: SandboxPermissions::UseDefault,
        })
        .await
        .unwrap();
    assert_eq!(output.exit_code, Some(0));
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "local");
}

#[cfg(target_os = "linux")]
fn assert_refused_settings(workspace: &Path, path: &Path, cause: &str) {
    let config = config_from_file(workspace, path).expect("parse the requested opt-out");
    assert!(!config.settings.enabled);
    let executor = command_executor_from_config(Ok(config), WORKSPACE_WRITE);
    let refusal = executor.sandbox_refusal().expect("must not opt out");
    assert!(
        refusal.contains("cannot trust the sandbox opt-out"),
        "{refusal}"
    );
    assert!(refusal.contains(cause), "{refusal}");
}

#[cfg(target_os = "linux")]
#[test]
fn linux_sandbox_opt_out_refuses_workspace_settings_and_aliases() -> anyhow::Result<()> {
    use std::fs;
    use std::os::unix::fs::symlink;

    let dir = private_settings_fixture()?;
    let workspace = dir.path().join("workspace");
    fs::create_dir(&workspace)?;
    let workspace_file = workspace.join("sandbox.json");
    fs::write(&workspace_file, r#"{"enabled":false}"#)?;
    let alias = dir.path().join("aliased-workspace");
    symlink(&workspace, &alias)?;
    for root in [&workspace, &alias] {
        assert_refused_settings(root, &workspace_file, "outside the workspace");
    }
    assert_refused_settings(
        &workspace,
        &alias.join("sandbox.json"),
        "without following links",
    );

    let global_file = dir.path().join("sandbox.json");
    symlink(&workspace_file, &global_file)?;
    assert_refused_settings(&workspace, &global_file, "without following links");
    fs::remove_file(&global_file)?;
    fs::write(&global_file, r#"{"enabled":false}"#)?;
    fs::remove_file(&workspace_file)?;
    symlink(&global_file, &workspace_file)?;
    assert_refused_settings(&workspace, &workspace_file, "outside the workspace");
    Ok(())
}

#[cfg(target_os = "linux")]
#[test]
fn linux_sandbox_opt_out_refuses_writable_or_hard_linked_settings() -> anyhow::Result<()> {
    use std::fs::{self, Permissions};
    use std::os::unix::fs::PermissionsExt;

    let dir = private_settings_fixture()?;
    let workspace = dir.path().join("workspace");
    let config_dir = dir.path().join("global");
    fs::create_dir(&workspace)?;
    fs::create_dir(&config_dir)?;
    fs::set_permissions(&config_dir, Permissions::from_mode(0o700))?;
    let settings_file = config_dir.join("sandbox.json");
    fs::write(&settings_file, r#"{"enabled":false}"#)?;
    fs::set_permissions(&settings_file, Permissions::from_mode(0o666))?;
    assert_refused_settings(&workspace, &settings_file, "group/other write access");

    fs::set_permissions(&settings_file, Permissions::from_mode(0o644))?;
    fs::set_permissions(&config_dir, Permissions::from_mode(0o777))?;
    assert_refused_settings(&workspace, &settings_file, "is not trusted");

    fs::set_permissions(&config_dir, Permissions::from_mode(0o755))?;
    fs::hard_link(&settings_file, workspace.join("alias.json"))?;
    assert_refused_settings(&workspace, &settings_file, "without other hard links");
    Ok(())
}

#[test]
fn sandbox_retry_adopts_refusal_and_recovers_only_into_confinement() {
    struct RecoveredSandbox;
    impl ToolCommandExecutor for RecoveredSandbox {
        fn confinement(&self) -> CommandConfinement {
            CommandConfinement::Sandbox(SandboxMode::WorkspaceWrite)
        }

        fn execute(&self, _: ToolCommandRequest) -> ToolCommandFuture<'_, ToolCommandOutput> {
            unreachable!("only the sandbox's reported confinement is under test")
        }
    }

    let workspace = Path::new("relative"); // Make sandbox startup fail without a host probe.
    let build =
        |json| command_executor_from_config(config_from_json(json, workspace), WORKSPACE_WRITE);
    let mut blocked = build("{}");
    let changed_refusal = build(r#"{"network":null}"#);
    let local = Arc::new(LocalToolCommandExecutor::default());
    assert!(should_adopt_sandbox_retry(
        blocked.as_ref(),
        changed_refusal.as_ref()
    ));
    assert!(!should_adopt_sandbox_retry(
        blocked.as_ref(),
        local.as_ref()
    ));
    assert!(!should_adopt_sandbox_retry(
        blocked.as_ref(),
        build("{}").as_ref()
    ));
    assert!(should_adopt_sandbox_retry(
        blocked.as_ref(),
        &RecoveredSandbox
    ));
    assert!(would_drop_sandbox_refusal(
        blocked.as_ref(),
        local.as_ref(),
        SandboxMode::ReadOnly,
    ));

    let mut permission = SessionPermissions::new(
        PermissionPreset::ApproveForMe,
        PermissionRules::empty(),
        false,
    );
    update_command_confinement(&mut permission, blocked.as_ref());
    let prompt = active_system_prompt("base", &permission, AccessReview::new(None, true));
    assert!(prompt.contains("Shell commands are refused"), "{prompt}");
    assert!(!prompt.contains("Run the command directly"), "{prompt}");
    for (input, boundary) in [
        (
            serde_json::json!({"command":"echo test"}),
            Boundary::SandboxUnavailable,
        ),
        (
            serde_json::json!({"command":"echo test","sandboxPermissions":"require_escalated","justification":"test"}),
            Boundary::OutsideSandbox,
        ),
    ] {
        let decision = decide(
            &PermissionCall::new("bash", &input),
            &permission.context(boundary),
        );
        assert_eq!(decision.action, DecisionAction::Deny);
        assert_eq!(Some(decision.reason.as_str()), blocked.sandbox_refusal());
    }

    permission.set_axes(PermissionPreset::FullAccess.axes());
    let handle = Mutex::new(Arc::clone(&blocked));
    assert_eq!(
        rebuild_command_executor_for_session(
            workspace,
            None,
            false,
            Vec::new(),
            &mut blocked,
            &handle,
            &mut permission,
            WORKSPACE_WRITE,
        )
        .mode,
        SandboxMode::DangerFullAccess,
    );
    assert_eq!(blocked.confinement(), CommandConfinement::Unconfined);
    assert!(permission.sandbox_refusal.is_none());
}
