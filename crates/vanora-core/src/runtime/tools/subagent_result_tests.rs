use std::collections::HashMap;
use std::path::Path;

use super::*;
use crate::runtime::subagents::SubagentModelSource;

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
fn result_header_shows_resolved_model() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let config = test_config(directory.path());
    let definitions = crate::runtime::subagents::discover_agents(
        &config.agent_user_dir,
        &config.agent_project_dir,
        AgentScope::User,
    )?
    .into_iter()
    .map(|definition| (definition.id.clone(), definition))
    .collect::<BTreeMap<_, _>>();
    let results = vec![crate::runtime::subagent_runtime::SubagentExecutionResult {
        agent: "worker".to_owned(),
        cwd: None,
        result: Ok("done".to_owned()),
    }];

    let (output, is_error) = format_subagent_results(results, &definitions, &config);
    assert!(!is_error);
    let header = output
        .lines()
        .find(|line| line.contains("model:"))
        .expect("the result header should show the resolved model");
    assert!(header.contains("parent-model"), "{header}");
    assert!(header.contains("(parent)"), "{header}");
    Ok(())
}

#[test]
fn result_headers_and_run_records_match_resolved_models() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let mut config = test_config(directory.path());
    config.subagent_models.roles.insert(
        "worker".to_owned(),
        crate::runtime::subagents::SubagentRoleModel {
            model: "openai/gpt-4.1-mini".to_owned(),
            source: SubagentModelSource::User,
        },
    );
    config.subagent_models.roles.insert(
        "reviewer".to_owned(),
        crate::runtime::subagents::SubagentRoleModel {
            model: "__missing_role_model__".to_owned(),
            source: SubagentModelSource::User,
        },
    );
    config.subagent_models.roles.insert(
        "planner".to_owned(),
        crate::runtime::subagents::SubagentRoleModel {
            model: "inherit".to_owned(),
            source: SubagentModelSource::User,
        },
    );
    let definitions = crate::runtime::subagents::discover_agents(
        &config.agent_user_dir,
        &config.agent_project_dir,
        AgentScope::User,
    )?
    .into_iter()
    .map(|definition| (definition.id.clone(), definition))
    .collect::<BTreeMap<_, _>>();
    let results = ["worker", "reviewer", "planner", "explorer"]
        .into_iter()
        .map(
            |agent| crate::runtime::subagent_runtime::SubagentExecutionResult {
                agent: agent.to_owned(),
                cwd: None,
                result: Ok("done".to_owned()),
            },
        )
        .collect();
    let (output, is_error) = format_subagent_results(results, &definitions, &config);
    assert!(!is_error);
    assert!(
        output.contains("1. worker [model: openai/gpt-4.1-mini (user)]"),
        "{output}"
    );
    assert!(
        output.contains("2. reviewer [model: parent-model (parent)]"),
        "{output}"
    );
    assert!(!output.contains("__missing_role_model__"), "{output}");
    assert!(
        output.contains("3. planner [model: parent-model (parent)]"),
        "{output}"
    );
    assert!(
        output.contains("4. explorer [model: parent-model (parent)]"),
        "{output}"
    );

    let parsed = parse_subagent_invocation(&json!({"tasks": [
        {"agent": "worker", "isolation": "direct", "task": "one"},
        {"agent": "reviewer", "isolation": "direct", "task": "two"},
        {"agent": "planner", "isolation": "direct", "task": "three"}
    ]}))?;
    let start = subagent_start(
        &parsed.invocation,
        &invocation_tasks(&parsed.invocation),
        &definitions,
        &config,
    );
    assert_eq!(start.tasks[0].model.as_deref(), Some("openai/gpt-4.1-mini"));
    assert_eq!(start.tasks[0].model_source.as_deref(), Some("user"));
    assert_eq!(start.tasks[1].model.as_deref(), Some("parent-model"));
    assert_eq!(start.tasks[1].model_source.as_deref(), Some("parent"));
    assert_eq!(start.tasks[2].model.as_deref(), Some("parent-model"));
    assert_eq!(start.tasks[2].model_source.as_deref(), Some("parent"));
    Ok(())
}

#[test]
fn same_provider_qualified_parent_selector_is_not_reported_as_fallback() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let config = test_config(directory.path());
    let mut definition = crate::runtime::subagents::discover_agents(
        &config.agent_user_dir,
        &config.agent_project_dir,
        AgentScope::User,
    )?
    .into_iter()
    .find(|definition| definition.id == "worker")
    .expect("worker definition");
    definition.model = Some("anthropic/parent-model".to_owned());
    let (identity, source, fallback) = config.resolved_subagent_model_identity(&definition)?;
    assert_eq!(identity.provider, "anthropic");
    assert_eq!(identity.model_id, "parent-model");
    assert_eq!(source, "definition");
    assert_eq!(fallback, None);
    Ok(())
}

#[test]
fn shared_role_parallel_tasks_keep_distinct_per_task_models() -> Result<()> {
    let directory = tempfile::tempdir()?;
    let config = test_config(directory.path());
    let definitions = crate::runtime::subagents::discover_agents(
        &config.agent_user_dir,
        &config.agent_project_dir,
        AgentScope::User,
    )?
    .into_iter()
    .map(|definition| (definition.id.clone(), definition))
    .collect::<BTreeMap<_, _>>();
    let parsed = parse_subagent_invocation(&json!({
        "tasks": [
            {"agent": "general", "task": "first", "isolation": "direct", "model": "openai/gpt-4.1-mini"},
            {"agent": "general", "task": "second", "isolation": "direct"}
        ]
    }))?;
    let tasks = invocation_tasks(&parsed.invocation);
    let start = subagent_start(&parsed.invocation, &tasks, &definitions, &config);
    assert_eq!(start.tasks[0].agent, "general");
    assert_eq!(start.tasks[0].model.as_deref(), Some("openai/gpt-4.1-mini"));
    assert_eq!(start.tasks[0].model_source.as_deref(), Some("definition"));
    assert_eq!(start.tasks[1].agent, "general");
    assert_eq!(start.tasks[1].model.as_deref(), Some("parent-model"));
    assert_eq!(start.tasks[1].model_source.as_deref(), Some("parent"));

    let results = tasks
        .iter()
        .map(
            |task| crate::runtime::subagent_runtime::SubagentExecutionResult {
                agent: task.agent.clone(),
                cwd: None,
                result: Ok("done".to_owned()),
            },
        )
        .collect();
    let (output, is_error) = format_subagent_results_for_invocation(
        results,
        &parsed.invocation,
        None,
        &definitions,
        &config,
    );
    assert!(!is_error);
    assert!(
        output.contains("1. general [model: openai/gpt-4.1-mini (definition)]"),
        "{output}"
    );
    assert!(
        output.contains("2. general [model: parent-model (parent)]"),
        "{output}"
    );
    Ok(())
}
