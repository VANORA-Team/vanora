use std::collections::HashMap;
use std::path::Path;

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
