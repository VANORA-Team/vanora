use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::runtime::subagents::{
    ResolvedSubagentModel, SubagentModelSource, SubagentModels, SubagentRoleModel,
};

use super::*;

fn test_config(root: &Path) -> SubagentConfig {
    SubagentConfig {
        provider: "anthropic".parse().expect("provider"),
        api: None,
        model: "parent-model".to_owned(),
        api_key: String::new(),
        api_key_override: None,
        base_url_override: None,
        base_url: None,
        google_cloud_project: None,
        google_cloud_location: None,
        agent_user_dir: root.join("user-agents"),
        agent_project_dir: root.join("project-agents"),
        plugin_subagent_paths: Vec::new(),
        subagent_models: Default::default(),
        fork_messages: Default::default(),
        request_options: crate::runtime::ProviderRequestOptions::default(),
        provider_overrides: HashMap::new(),
        codemode_mode: crate::runtime::CodeModeMode::On,
        codemode_inline_budget: None,
        tool_execution_mode: crate::runtime::ToolExecutionMode::Sequential,
        system_prompt: String::new(),
        origin: None,
        team: Default::default(),
        lifecycle: Default::default(),
        mcp: None,
        computer_use: None,
    }
}

#[test]
fn list_shows_builtin_roles_and_resolved_models() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut config = test_config(directory.path());
    config.subagent_models.roles.insert(
        "planner".to_owned(),
        SubagentRoleModel {
            model: "claude-haiku-4-5".to_owned(),
            source: SubagentModelSource::User,
        },
    );

    let (output, is_error) = list_subagents(&json!({"action": "list"}), &config)?;
    assert!(!is_error);
    assert!(output.contains("`general` (builtin)"), "{output}");
    assert!(!output.contains("`default`"), "{output}");
    assert!(
        output.contains(
            "access: writable, isolation: required per call (direct | worktree), tools: inherited"
        ),
        "{output}"
    );
    assert!(output.contains("`explorer` (builtin)"));
    assert!(output.contains("`worker` (builtin)"));
    assert!(
        output.contains(
            "access: writable, isolation: required per call (direct | worktree), tools: read, write, edit"
        ),
        "{output}"
    );
    assert!(output.contains("`planner` (builtin)"));
    assert!(output.contains("model: claude-haiku-4-5 (user)"));
    assert!(output.contains("`reviewer` (builtin)"));
    assert!(
        output.contains(
            "access: read-only, isolation: required per call (direct | worktree), tools: read, grep, find, ls"
        ),
        "{output}"
    );
    assert!(output.contains("model: parent-model (parent)"));

    config.subagent_models.roles.insert(
        "planner".to_owned(),
        SubagentRoleModel {
            model: "__missing_role_model__".to_owned(),
            source: SubagentModelSource::User,
        },
    );
    let (output, is_error) = list_subagents(&json!({"action": "list"}), &config)?;
    assert!(!is_error);
    assert!(
        !output.contains("__missing_role_model__"),
        "unavailable role models must report the actual parent fallback: {output}"
    );
    Ok(())
}

#[tokio::test]
async fn project_subagent_approval_uses_discovered_definitions_and_effective_policy() -> Result<()>
{
    use crate::runtime::permissions::{
        ApprovalPolicy, GranularApprovalPolicy, PermissionAxes, SandboxMode,
    };

    let directory = tempfile::tempdir()?;
    let config = test_config(directory.path());
    let discover = || {
        discover_agent_catalog(
            &config.agent_user_dir,
            &config.agent_project_dir,
            AgentScope::Both,
        )
    };
    assert!(discover()?.1.is_empty());

    std::fs::create_dir_all(&config.agent_project_dir)?;
    std::fs::write(
        config.agent_project_dir.join("worker.toml"),
        "name = \"worker\"\ndescription = \"project worker\"\ntools = [\"read\"]\ndeveloper_instructions = \"Instructions\"\n",
    )?;
    let (definitions, project_ids) = discover()?;
    assert_eq!(project_ids, HashSet::from(["worker".to_owned()]));
    let definition = &definitions["worker"];
    assert!(!definition.builtin);
    let mut updated = definition.clone();
    updated.disallowed_tools.push("read".to_owned());
    assert_ne!(
        project_subagent_grant_key(definition),
        project_subagent_grant_key(&updated)
    );

    for (approval, disabled) in [
        (ApprovalPolicy::Never, true),
        (
            ApprovalPolicy::Granular(GranularApprovalPolicy {
                project_mcp: true,
                ..Default::default()
            }),
            true,
        ),
        (
            ApprovalPolicy::Granular(GranularApprovalPolicy {
                project_agents: true,
                ..Default::default()
            }),
            false,
        ),
    ] {
        let permissions = SessionPermissions::from_axes(
            PermissionAxes::new(SandboxMode::WorkspaceWrite, approval),
            PermissionRules::empty(),
            true,
        );
        let mut grants = HashSet::from([project_subagent_grant_key(definition)]);
        let result = confirm_project_agents(
            &std::collections::BTreeSet::from(["worker".to_owned()]),
            &definitions,
            &json!({"agent": "worker"}),
            &ChildPermission::inherit(&permissions),
            None,
            &mut grants,
            &CancellationToken::new(),
        )
        .await;
        if disabled {
            result.expect_err("disabled approval cannot reuse a grant");
        } else {
            result?;
        }
    }
    Ok(())
}

#[tokio::test]
async fn model_validation_accepts_the_parent_and_falls_back_for_a_missing_role_model() -> Result<()>
{
    let directory = tempfile::tempdir()?;
    let config = test_config(directory.path());
    assert!(
        config
            .validate_subagent_model(&ResolvedSubagentModel {
                model: "parent-model".to_owned(),
                source: SubagentModelSource::Parent,
            })
            .is_ok()
    );
    // A saved role model can outlive its catalog entry. The dispatch continues
    // with the session's current model instead of failing validation.
    assert!(
        config
            .validate_subagent_model(&ResolvedSubagentModel {
                model: "__missing_role_model__".to_owned(),
                source: SubagentModelSource::User,
            })
            .is_ok()
    );
    let (provider, _) = config
        .subagent_client(&ResolvedSubagentModel {
            model: "__missing_role_model__".to_owned(),
            source: SubagentModelSource::User,
        })
        .await?;
    assert_eq!(provider.history_identity().2, "parent-model");
    Ok(())
}

#[tokio::test]
async fn qualified_role_model_uses_its_own_provider() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut config = test_config(directory.path());
    config.provider_overrides.insert(
        "openai".to_owned(),
        crate::runtime::session_config::RuntimeProviderOverrides {
            api_key: Some("test-openai-key".to_owned()),
            ..Default::default()
        },
    );
    let resolved = ResolvedSubagentModel {
        model: "openai/gpt-4.1-mini".to_owned(),
        source: SubagentModelSource::User,
    };
    config.validate_subagent_model(&resolved)?;
    let (provider, child) = config.subagent_client(&resolved).await?;
    assert_eq!(provider.history_identity().0, "openai");
    assert_eq!(provider.history_identity().2, "gpt-4.1-mini");
    assert_eq!(
        child.context("child provider settings")?.api_key,
        "test-openai-key"
    );
    assert_eq!(config.provider.id(), "anthropic");
    Ok(())
}

#[test]
fn list_reports_plugin_origin_scope_availability_and_invalid_roles() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut config = test_config(directory.path());
    let plugin_dir = directory.path().join("plugin-agents");
    std::fs::create_dir_all(&plugin_dir)?;
    std::fs::create_dir_all(&config.agent_user_dir)?;
    std::fs::create_dir_all(&config.agent_project_dir)?;
    std::fs::write(
        plugin_dir.join("plugin-role.toml"),
        "name = \"plugin-only\"\ndescription = \"plugin role\"\ntools = [\"read\"]\n",
    )?;
    config.plugin_subagent_paths = vec![plugin_dir];
    std::fs::write(
        config.agent_user_dir.join("user-role.toml"),
        "name = \"user-only\"\ndescription = \"user role\"\ntools = [\"read\"]\n",
    )?;
    std::fs::write(
        config.agent_user_dir.join("direct-writer.toml"),
        "name = \"direct-writer\"\ndescription = \"direct writer\"\ntools = [\"write\"]\nisolation = \"none\"\n",
    )?;
    std::fs::write(
        config.agent_user_dir.join("bad-tool.toml"),
        "name = \"bad-tool\"\ndescription = \"parent tool\"\ntools = [\"agent\"]\n",
    )?;
    std::fs::write(
        config.agent_project_dir.join("worker-file.toml"),
        "name = \"worker\"\ndescription = \"project worker\"\ntools = [\"read\"]\n",
    )?;
    std::fs::write(
        config.agent_project_dir.join("project-role.toml"),
        "name = \"project-only\"\ndescription = \"project role\"\ntools = [\"read\"]\n",
    )?;

    let (user, is_error) =
        list_subagents(&json!({"action": "list", "agentScope": "user"}), &config)?;
    assert!(!is_error);
    assert!(user.contains("`plugin-only` (plugin)"), "{user}");
    assert!(user.contains("`user-only` (user)"), "{user}");
    assert!(user.contains("`direct-writer` (user)"), "{user}");
    assert!(user.contains("`worker` (builtin)"), "{user}");
    assert!(!user.contains("`project-only`"), "{user}");
    assert!(
        user.contains("availability: unavailable (invalid_tools)"),
        "{user}"
    );

    let (project, is_error) =
        list_subagents(&json!({"action": "list", "agentScope": "project"}), &config)?;
    assert!(!is_error);
    assert!(project.contains("`worker` (project)"), "{project}");
    assert!(project.contains("`project-only` (project)"), "{project}");
    assert!(!project.contains("`plugin-only`"), "{project}");
    assert!(!project.contains("`user-only`"), "{project}");
    assert!(
        project.contains("availability: needs_confirmation (project_role_confirmation)"),
        "{project}"
    );

    let (both, is_error) =
        list_subagents(&json!({"action": "list", "agentScope": "both"}), &config)?;
    assert!(!is_error);
    assert!(
        both.contains("`worker` (project): project worker"),
        "{both}"
    );
    assert!(both.contains("`plugin-only` (plugin)"), "{both}");
    assert!(both.contains("`user-only` (user)"), "{both}");
    assert!(both.contains("Project agents will require your confirmation before they run."));

    assert!(list_subagents(&json!({"action": "list", "agentScope": "all"}), &config).is_err());
    assert!(list_subagents(&json!({"action": "list", "extra": true}), &config).is_err());
    Ok(())
}

#[tokio::test]
async fn old_model_only_roles_are_not_dispatchable_and_scope_matches_listing() -> Result<()> {
    use crate::runtime::permissions::{ApprovalPolicy, PermissionAxes, SandboxMode};

    let directory = tempfile::tempdir()?;
    let mut config = test_config(directory.path());
    config.subagent_models.roles.insert(
        "ghost".to_owned(),
        SubagentRoleModel {
            model: "ghost-model".to_owned(),
            source: SubagentModelSource::User,
        },
    );
    std::fs::create_dir_all(&config.agent_project_dir)?;
    std::fs::write(
        config.agent_project_dir.join("project-role.toml"),
        "name = \"project-only\"\ndescription = \"project role\"\ntools = [\"read\"]\nisolation = \"none\"\n",
    )?;
    let (listed, _) = list_subagents(&json!({"action": "list", "agentScope": "both"}), &config)?;
    assert!(!listed.contains("`ghost`"), "{listed}");

    let workspace = ToolWorkspace::local(directory.path())?;
    let executor: Arc<dyn ToolCommandExecutor> =
        Arc::new(crate::runtime::tool_command::LocalToolCommandExecutor::default());
    let permissions = SessionPermissions::from_axes(
        PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never),
        PermissionRules::empty(),
        false,
    );
    let mut allowed = HashSet::new();
    let cancellation = CancellationToken::new();

    let error = super::run_subagents(
        &json!({"agent": "ghost", "isolation": "direct", "task": "run", "background": false}),
        directory.path(),
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut allowed,
        &config,
        None,
        None,
        &cancellation,
        &mut SubagentToolMetadata::default(),
    )
    .await
    .expect_err("model-only role must not be dispatchable");
    assert!(error.to_string().contains("was not found"), "{error:#}");

    let error = super::run_subagents(
        &json!({"agent": "project-only", "isolation": "direct", "task": "run", "background": false, "agentScope": "user"}),
        directory.path(),
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut allowed,
        &config,
        None,
        None,
        &cancellation,
        &mut SubagentToolMetadata::default(),
    )
    .await
    .expect_err("user scope must not dispatch a project role");
    assert!(error.to_string().contains("was not found"), "{error:#}");
    assert!(
        error.to_string().contains("agentScope"),
        "project-only role hint should mention agentScope: {error:#}"
    );

    let isolation_mismatch = super::run_subagents(
        &json!({"agent": "project-only", "isolation": "worktree", "task": "run", "background": false, "agentScope": "both"}),
        directory.path(),
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut allowed,
        &config,
        None,
        None,
        &cancellation,
        &mut SubagentToolMetadata::default(),
    )
    .await
    .expect_err("custom role declaring isolation=none must reject worktree");
    assert!(
        isolation_mismatch
            .to_string()
            .contains("requires isolation \"direct\""),
        "{isolation_mismatch:#}"
    );

    let error = super::run_subagents(
        &json!({"agent": "project-only", "isolation": "direct", "task": "run", "background": false, "agentScope": "both"}),
        directory.path(),
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut allowed,
        &config,
        None,
        None,
        &cancellation,
        &mut SubagentToolMetadata::default(),
    )
    .await
    .expect_err("project role requires confirmation when approval is disabled");
    assert!(
        error
            .to_string()
            .contains("project-defined subagents require confirmation"),
        "{error:#}"
    );
    Ok(())
}

#[tokio::test]
async fn revoking_workspace_trust_clears_project_role_grants() -> Result<()> {
    use crate::runtime::permissions::{ApprovalPolicy, PermissionAxes, SandboxMode};

    let directory = tempfile::tempdir()?;
    let mut config = test_config(directory.path());
    std::fs::create_dir_all(&config.agent_project_dir)?;
    std::fs::write(
        config.agent_project_dir.join("worker.toml"),
        "name = \"worker\"\ndescription = \"project worker\"\ntools = [\"read\"]\nisolation = \"none\"\n",
    )?;
    let (definitions, _) = discover_agent_catalog(
        &config.agent_user_dir,
        &config.agent_project_dir,
        AgentScope::Both,
    )?;
    let project_grant = project_subagent_grant_key(&definitions["worker"]);
    let mut allowed = HashSet::from([project_grant.clone(), "Bash(ls:*)".to_owned()]);

    let workspace = ToolWorkspace::local(directory.path())?;
    let executor: Arc<dyn ToolCommandExecutor> =
        Arc::new(crate::runtime::tool_command::LocalToolCommandExecutor::default());
    let permissions = SessionPermissions::from_axes(
        PermissionAxes::new(SandboxMode::WorkspaceWrite, ApprovalPolicy::Never),
        PermissionRules::empty(),
        false,
    );
    let cancellation = CancellationToken::new();

    // Simulate a session whose workspace trust was revoked: its project
    // directory is empty, so no project definition is loaded and any old grant
    // must not survive.
    config.agent_project_dir = PathBuf::new();
    let error = super::run_subagents(
        &json!({"agent": "missing", "isolation": "direct", "task": "run", "background": false, "agentScope": "both"}),
        directory.path(),
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut allowed,
        &config,
        None,
        None,
        &cancellation,
        &mut SubagentToolMetadata::default(),
    )
    .await
    .expect_err("unknown role after trust revocation");
    assert!(error.to_string().contains("was not found"), "{error:#}");
    assert!(
        !allowed.contains(&project_grant),
        "project grant must be cleared after trust revocation: {allowed:?}"
    );
    assert!(
        allowed.contains("Bash(ls:*)"),
        "non-project grants stay: {allowed:?}"
    );

    // A stale grant for a changed project definition is pruned too.
    let config = test_config(directory.path());
    let mut changed = definitions["worker"].clone();
    changed.disallowed_tools.push("read".to_owned());
    let stale_grant = project_subagent_grant_key(&changed);
    assert_ne!(stale_grant, project_grant);
    let mut allowed = HashSet::from([stale_grant]);
    let error = super::run_subagents(
        &json!({"agent": "missing", "isolation": "direct", "task": "run", "background": false, "agentScope": "both"}),
        directory.path(),
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut allowed,
        &config,
        None,
        None,
        &cancellation,
        &mut SubagentToolMetadata::default(),
    )
    .await
    .expect_err("unknown role");
    assert!(error.to_string().contains("was not found"), "{error:#}");
    assert!(
        !allowed
            .iter()
            .any(|grant| grant.starts_with(PROJECT_SUBAGENT_GRANT_PREFIX))
    );
    Ok(())
}

fn fixture_config(
    root: &Path,
    transport: Arc<crate::runtime::classifier::test_support::MockTransport>,
) -> Result<SubagentConfig> {
    use crate::runtime::provider::{ConfiguredProviderRuntime, ProviderKind};
    let models = crate::runtime::model_catalog::parse_provider_catalog(
        "fixture",
        json!({"models": [
            {"id": "parent-model", "api": "openai-completions"},
            {"id": "role-model", "api": "openai-completions"},
            {"id": "global-model", "api": "openai-completions"},
            {"id": "definition-model", "api": "openai-completions"},
            {"id": "org/slash-model", "api": "openai-completions"}
        ]}),
    )?;
    let mut config = test_config(root);
    config.provider = ProviderKind::with_runtime(
        None,
        ConfiguredProviderRuntime {
            id: "fixture".into(),
            name: None,
            base_url: Some("https://example.test/v1".into()),
            api_key: None,
            api: None,
            headers: Default::default(),
            auth_header: false,
            models,
        },
    );
    config.api = None;
    config.api_key = "test-fixture-key".to_owned();
    config.model = "parent-model".to_owned();
    config.request_options.http_transport = Some(transport);
    Ok(config)
}

fn completion_response(text: &str) -> crate::runtime::classifier::test_support::MockResponse {
    let chunk = json!({
        "id": "fixture",
        "object": "chat.completion.chunk",
        "model": "fixture-model",
        "choices": [{"index": 0, "delta": {"content": text}, "finish_reason": "stop"}]
    });
    crate::runtime::classifier::test_support::MockResponse::new(
        200,
        format!("data: {chunk}\n\ndata: [DONE]\n\n"),
    )
}

fn write_direct_role(config: &SubagentConfig, name: &str, model: Option<&str>) -> Result<()> {
    std::fs::create_dir_all(&config.agent_user_dir)?;
    let model_line = model
        .map(|model| format!("model = \"{model}\"\n"))
        .unwrap_or_default();
    std::fs::write(
        config.agent_user_dir.join(format!("{name}.toml")),
        format!(
            "name = \"{name}\"\ndescription = \"{name} role\"\ntools = [\"read\"]\nisolation = \"none\"\n{model_line}"
        ),
    )?;
    Ok(())
}

#[tokio::test]
async fn model_matrix_matches_catalog_list_dispatch_and_run_records() -> Result<()> {
    use crate::runtime::classifier::test_support::MockTransport;
    use crate::runtime::permissions::PermissionPreset;

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let transport =
        MockTransport::with_responses((0..8).map(|_| completion_response("ok")).collect());
    let mut config = fixture_config(root, transport.clone())?;
    write_direct_role(&config, "worker", None)?;
    write_direct_role(&config, "fixed", Some("definition-model"))?;
    write_direct_role(&config, "inherit-role", Some("inherit"))?;
    config.subagent_models = SubagentModels {
        model: Some(SubagentRoleModel {
            model: "global-model".to_owned(),
            source: SubagentModelSource::User,
        }),
        roles: std::collections::BTreeMap::from([
            (
                "worker".to_owned(),
                SubagentRoleModel {
                    model: "role-model".to_owned(),
                    source: SubagentModelSource::Project,
                },
            ),
            (
                "fixed".to_owned(),
                SubagentRoleModel {
                    model: "role-model".to_owned(),
                    source: SubagentModelSource::User,
                },
            ),
            (
                "inherit-role".to_owned(),
                SubagentRoleModel {
                    model: "role-model".to_owned(),
                    source: SubagentModelSource::User,
                },
            ),
        ]),
    };
    let workspace = ToolWorkspace::local(root)?;
    let executor: Arc<dyn ToolCommandExecutor> =
        Arc::new(crate::runtime::tool_command::LocalToolCommandExecutor::default());
    let permissions = SessionPermissions::from_axes(
        PermissionPreset::FullAccess.axes(),
        PermissionRules::empty(),
        false,
    );
    let cancellation = CancellationToken::new();
    let mut allowed = HashSet::new();

    #[allow(clippy::too_many_arguments)]
    async fn run_foreground(
        config: &SubagentConfig,
        root: &Path,
        workspace: &ToolWorkspace,
        executor: &Arc<dyn ToolCommandExecutor>,
        permissions: &SessionPermissions,
        cancellation: &CancellationToken,
        allowed: &mut HashSet<String>,
        agent: &str,
    ) -> Result<(String, bool)> {
        super::run_subagents(
            &json!({"agent": agent, "isolation": "direct", "task": "say hi", "background": false}),
            root,
            workspace,
            executor,
            ChildPermission::inherit(permissions),
            None,
            allowed,
            config,
            None,
            None,
            cancellation,
            &mut SubagentToolMetadata::default(),
        )
        .await
    }

    let (output, failed) = run_foreground(
        &config,
        root,
        &workspace,
        &executor,
        &permissions,
        &cancellation,
        &mut allowed,
        "fixed",
    )
    .await?;
    assert!(!failed, "{output}");
    assert!(
        output.contains("[model: definition-model (definition)]"),
        "{output}"
    );
    assert_eq!(
        transport.request_body(0)["model"],
        json!("definition-model")
    );

    let (output, failed) = run_foreground(
        &config,
        root,
        &workspace,
        &executor,
        &permissions,
        &cancellation,
        &mut allowed,
        "inherit-role",
    )
    .await?;
    assert!(!failed, "{output}");
    assert!(
        output.contains("[model: parent-model (parent)]"),
        "{output}"
    );
    assert_eq!(transport.request_body(1)["model"], json!("parent-model"));

    let (output, failed) = run_foreground(
        &config,
        root,
        &workspace,
        &executor,
        &permissions,
        &cancellation,
        &mut allowed,
        "worker",
    )
    .await?;
    assert!(!failed, "{output}");
    assert!(output.contains("[model: role-model (project)]"), "{output}");
    assert_eq!(transport.request_body(2)["model"], json!("role-model"));

    // Clearing the role override falls back to the global setting.
    config.subagent_models.roles.remove("worker");
    let (output, failed) = run_foreground(
        &config,
        root,
        &workspace,
        &executor,
        &permissions,
        &cancellation,
        &mut allowed,
        "worker",
    )
    .await?;
    assert!(!failed, "{output}");
    assert!(output.contains("[model: global-model (user)]"), "{output}");
    assert_eq!(transport.request_body(3)["model"], json!("global-model"));

    // Clearing the global setting falls back to the parent model.
    config.subagent_models.model = None;
    let (output, failed) = run_foreground(
        &config,
        root,
        &workspace,
        &executor,
        &permissions,
        &cancellation,
        &mut allowed,
        "worker",
    )
    .await?;
    assert!(!failed, "{output}");
    assert!(
        output.contains("[model: parent-model (parent)]"),
        "{output}"
    );
    assert_eq!(transport.request_body(4)["model"], json!("parent-model"));

    // A slash-containing model ID configured on the current provider stays
    // with that provider.
    config.subagent_models.roles.insert(
        "worker".to_owned(),
        SubagentRoleModel {
            model: "org/slash-model".to_owned(),
            source: SubagentModelSource::User,
        },
    );
    let (display_model, display_source) = super::subagent_model_display(&config, &{
        let definitions = crate::runtime::subagents::discover_agents(
            &config.agent_user_dir,
            &config.agent_project_dir,
            AgentScope::User,
        )?;
        definitions
            .into_iter()
            .find(|definition| definition.id == "worker")
            .expect("worker")
    });
    assert_eq!(display_model, "org/slash-model");
    assert_eq!(display_source, "user");
    let (output, failed) = run_foreground(
        &config,
        root,
        &workspace,
        &executor,
        &permissions,
        &cancellation,
        &mut allowed,
        "worker",
    )
    .await?;
    assert!(!failed, "{output}");
    assert!(
        output.contains("[model: org/slash-model (user)]"),
        "{output}"
    );
    assert_eq!(transport.request_body(5)["model"], json!("org/slash-model"));

    // Missing configured models fall back to the parent model everywhere:
    // display, result header, dispatch request and catalog identity.
    config.subagent_models.roles.insert(
        "worker".to_owned(),
        SubagentRoleModel {
            model: "__missing_role_model__".to_owned(),
            source: SubagentModelSource::User,
        },
    );
    let (output, failed) = run_foreground(
        &config,
        root,
        &workspace,
        &executor,
        &permissions,
        &cancellation,
        &mut allowed,
        "worker",
    )
    .await?;
    assert!(!failed, "{output}");
    assert!(
        output.contains("[model: parent-model (parent)]"),
        "{output}"
    );
    assert!(!output.contains("__missing_role_model__"), "{output}");
    assert_eq!(transport.request_body(6)["model"], json!("parent-model"));

    let definitions = crate::runtime::subagents::discover_agents(
        &config.agent_user_dir,
        &config.agent_project_dir,
        AgentScope::User,
    )?;
    let mut resolved = std::collections::BTreeMap::new();
    for definition in &definitions {
        if let Ok(identity) = config.resolved_subagent_model_identity(definition) {
            resolved.insert(definition.id.clone(), identity);
        }
    }
    let catalog = crate::runtime::subagents::build_subagent_catalog_with_resolved(
        &config.agent_user_dir,
        &config.agent_project_dir,
        AgentScope::User,
        &[],
        &config.subagent_models,
        Some(config.provider.id()),
        Some(&config.model),
        true,
        Some(&resolved),
    )?;
    let worker = catalog
        .roles
        .iter()
        .find(|role| role.id == "worker")
        .unwrap();
    assert_eq!(
        worker.selected_model.as_deref(),
        Some("__missing_role_model__")
    );
    assert_eq!(worker.source, "user");
    assert_eq!(worker.effective_source, "parent");
    assert_eq!(worker.fallback_reason.as_deref(), Some("model_unavailable"));
    assert_eq!(
        worker
            .resolved_model
            .as_ref()
            .map(|model| (model.provider.as_str(), model.model_id.as_str())),
        Some(("fixture", "parent-model"))
    );

    // Cross-provider selector: display/run record report provider/model and
    // the actual client identity uses that provider.
    config.subagent_models.roles.insert(
        "worker".to_owned(),
        SubagentRoleModel {
            model: "openai/gpt-4.1-mini".to_owned(),
            source: SubagentModelSource::User,
        },
    );
    config.provider_overrides.insert(
        "openai".to_owned(),
        crate::runtime::session_config::RuntimeProviderOverrides {
            api_key: Some("test-openai-key".to_owned()),
            ..Default::default()
        },
    );
    let definition = definitions
        .iter()
        .find(|definition| definition.id == "worker")
        .unwrap()
        .clone();
    let (model, source) = super::subagent_model_display(&config, &definition);
    assert_eq!(model, "openai/gpt-4.1-mini");
    assert_eq!(source, "user");
    let parsed = parse_subagent_invocation(
        &json!({"agent": "worker", "isolation": "direct", "task": "hi"}),
    )?;
    let start = super::subagent_start(
        &parsed.invocation,
        &invocation_tasks(&parsed.invocation),
        &definitions
            .iter()
            .cloned()
            .map(|definition| (definition.id.clone(), definition))
            .collect(),
        &config,
    );
    assert_eq!(start.tasks[0].model.as_deref(), Some("openai/gpt-4.1-mini"));
    assert_eq!(start.tasks[0].model_source.as_deref(), Some("user"));
    let (provider, _) = config
        .subagent_client(&ResolvedSubagentModel {
            model: "openai/gpt-4.1-mini".to_owned(),
            source: SubagentModelSource::User,
        })
        .await?;
    assert_eq!(provider.history_identity().0, "openai");
    assert_eq!(provider.history_identity().2, "gpt-4.1-mini");
    Ok(())
}

#[tokio::test]
async fn single_launch_model_override_is_recorded_and_kept_on_resume() -> Result<()> {
    use crate::runtime::classifier::test_support::MockTransport;
    use crate::runtime::permissions::PermissionPreset;
    use crate::runtime::subagent_runtime::BackgroundSubagentStatus;

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let transport = MockTransport::with_responses(vec![
        completion_response("first answer"),
        completion_response("second answer"),
    ]);
    let mut config = fixture_config(root, transport.clone())?;
    write_direct_role(&config, "worker", None)?;
    let workspace = ToolWorkspace::local(root)?;
    let executor: Arc<dyn ToolCommandExecutor> =
        Arc::new(crate::runtime::tool_command::LocalToolCommandExecutor::default());
    let permissions = SessionPermissions::from_axes(
        PermissionPreset::FullAccess.axes(),
        PermissionRules::empty(),
        false,
    );
    let cancellation = CancellationToken::new();
    let mut allowed = HashSet::new();
    let manager = BackgroundSubagentManager::new();

    let mut metadata = SubagentToolMetadata::default();
    let (content, failed) = super::run_subagents(
        &json!({
            "agent": "worker",
            "isolation": "direct",
            "task": "first task",
            "model": "role-model",
            "background": true
        }),
        root,
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut allowed,
        &config,
        Some(&manager),
        None,
        &cancellation,
        &mut metadata,
    )
    .await?;
    assert!(!failed, "{content}");
    let task_id = metadata
        .task_id
        .or_else(|| {
            manager
                .runs()
                .first()
                .map(|snapshot| snapshot.task_id.clone())
        })
        .expect("background task id");
    let settled = manager
        .wait(&task_id, &cancellation, Some(Duration::from_secs(5)))
        .await?
        .expect("background task settles");
    assert_eq!(
        settled.status,
        BackgroundSubagentStatus::Completed,
        "{settled:?}"
    );
    assert_eq!(settled.steps[0].model.as_deref(), Some("role-model"));
    assert_eq!(settled.steps[0].model_source.as_deref(), Some("definition"));
    assert_eq!(transport.request_body(0)["model"], json!("role-model"));

    // Changing the role setting must not change the saved model on resume.
    config.subagent_models.roles.insert(
        "worker".to_owned(),
        SubagentRoleModel {
            model: "global-model".to_owned(),
            source: SubagentModelSource::User,
        },
    );
    let (content, failed) = super::run_subagents(
        &json!({
            "resume": task_id,
            "task": "second task",
            "background": false
        }),
        root,
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut allowed,
        &config,
        Some(&manager),
        None,
        &cancellation,
        &mut SubagentToolMetadata::default(),
    )
    .await?;
    assert!(!failed, "{content}");
    assert!(content.contains("second answer"), "{content}");
    assert_eq!(transport.request_body(1)["model"], json!("role-model"));
    Ok(())
}

#[tokio::test]
async fn project_role_allow_session_grant_is_reused_without_confirmation() -> Result<()> {
    use crate::runtime::classifier::test_support::MockTransport;
    use crate::runtime::interaction::InteractionEvent;
    use crate::runtime::permissions::{
        ApprovalPolicy, GranularApprovalPolicy, PermissionAxes, SandboxMode,
    };

    let directory = tempfile::tempdir()?;
    let root = directory.path();
    let transport = MockTransport::with_responses(vec![
        completion_response("project answer"),
        completion_response("second answer"),
    ]);
    let config = fixture_config(root, transport.clone())?;
    std::fs::create_dir_all(&config.agent_project_dir)?;
    std::fs::write(
        config.agent_project_dir.join("worker.toml"),
        "name = \"worker\"\ndescription = \"project worker\"\ntools = [\"read\"]\nisolation = \"none\"\n",
    )?;
    let workspace = ToolWorkspace::local(root)?;
    let executor: Arc<dyn ToolCommandExecutor> =
        Arc::new(crate::runtime::tool_command::LocalToolCommandExecutor::default());
    let permissions = SessionPermissions::from_axes(
        PermissionAxes::new(
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::Granular(GranularApprovalPolicy {
                project_agents: true,
                ..Default::default()
            }),
        ),
        PermissionRules::empty(),
        false,
    );
    let cancellation = CancellationToken::new();
    let mut allowed = HashSet::new();
    let (interaction, mut requests) = InteractionClient::channel();

    let input = json!({"agent": "worker", "isolation": "direct", "task": "first", "background": false, "agentScope": "both"});
    let mut metadata = SubagentToolMetadata::default();
    let run = super::run_subagents(
        &input,
        root,
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        Some(&interaction),
        &mut allowed,
        &config,
        None,
        None,
        &cancellation,
        &mut metadata,
    );
    let responder = async {
        let request = loop {
            if let InteractionEvent::Request(request) = requests.recv().await.unwrap() {
                break request;
            }
        };
        assert!(matches!(
            request.kind(),
            InteractionKind::Permission { tool_name, .. } if tool_name == "project subagent"
        ));
        request
            .respond(InteractionResponse::Permission(
                PermissionDecision::AllowSession,
            ))
            .unwrap();
    };
    let (result, ()) = tokio::join!(run, responder);
    let (content, failed) = result?;
    assert!(!failed, "{content}");
    assert_eq!(transport.request_body(0)["model"], json!("parent-model"));
    let definitions = crate::runtime::subagents::discover_agents(
        &config.agent_user_dir,
        &config.agent_project_dir,
        AgentScope::Both,
    )?;
    let project_worker = definitions
        .iter()
        .find(|definition| definition.id == "worker")
        .expect("project worker");
    assert!(
        allowed.contains(&project_subagent_grant_key(project_worker)),
        "AllowSession must store the project role grant: {allowed:?}"
    );

    // The stored grant authorizes the unchanged project definition without a
    // new interaction request.
    let (content, failed) = super::run_subagents(
        &json!({"agent": "worker", "isolation": "direct", "task": "second", "background": false, "agentScope": "both"}),
        root,
        &workspace,
        &executor,
        ChildPermission::inherit(&permissions),
        None,
        &mut allowed,
        &config,
        None,
        None,
        &cancellation,
        &mut SubagentToolMetadata::default(),
    )
    .await?;
    assert!(!failed, "{content}");
    assert_eq!(transport.request_body(1)["model"], json!("parent-model"));
    Ok(())
}
