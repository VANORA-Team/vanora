use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::runtime::subagents::{ResolvedSubagentModel, SubagentModelSource, SubagentRoleModel};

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
    assert!(output.contains("`explorer` (builtin)"));
    assert!(output.contains("`worker` (builtin)"));
    assert!(output.contains("`planner` (builtin)"));
    assert!(output.contains("model: claude-haiku-4-5 (user)"));
    assert!(output.contains("`reviewer` (builtin)"));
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
