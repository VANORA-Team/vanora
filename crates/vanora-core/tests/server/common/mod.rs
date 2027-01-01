use std::path::Path;

// Both the integration harness and the server unit tests supply this module.
use super::runtime::{
    ProviderKind, RunConfig, SessionId, SessionMetadata, SessionStore, ThinkingSelection,
};

pub fn test_config(tool_dir: &Path, model: &str, thinking: ThinkingSelection) -> RunConfig {
    RunConfig {
        provider: "openai".parse::<ProviderKind>().expect("openai provider"),
        api: None,
        model: model.to_owned(),
        api_key: "test-key".to_owned(),
        api_key_override: Some("test-key".to_owned()),
        base_url_override: Some("http://127.0.0.1:1".to_owned()),
        base_url: Some("http://127.0.0.1:1".to_owned()),
        google_cloud_project: None,
        google_cloud_location: None,
        tool_dir: tool_dir.to_path_buf(),
        workspace_trusted: true,
        no_context_files: true,
        system_prompt: None,
        append_system_prompt: Vec::new(),
        agent_user_dir: tool_dir.join(".vanora/agents"),
        agent_project_dir: tool_dir.join(".vanora/agents"),
        request_options: Default::default(),
        thinking_selection: thinking,
        permission_mode: Default::default(),
        permission_preset: None,
        sandbox_mode: None,
        approval_policy: None,
        auto_review: None,
        tool_execution_mode: Default::default(),
        mcp: Default::default(),
        scoped_models: Vec::new(),
        auto_resize_images: true,
        project: None,
    }
}

/// A saved conversation for tests that start at a restore boundary.
pub fn saved_session(store: &SessionStore, dir: &Path, model: &str) -> SessionId {
    let snapshot = store
        .create(SessionMetadata::new(serde_json::json!({
            "provider": "openai",
            "model": model,
            "cwd": dir,
        })))
        .expect("create saved test conversation");
    store
        .append(
            snapshot.id,
            "message",
            serde_json::json!({"type": "user", "payload": "Saved test history"}),
        )
        .expect("seed saved test history");
    snapshot.id
}
