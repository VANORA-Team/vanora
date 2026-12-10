//! `AgentSession` tests that span construction, persistence, settings,
//! goals, forks, and model switching.

use super::*;

#[cfg(test)]
mod session_initialization_tests {
    use super::*;
    use crate::runtime::session_read::session_fork_messages;
    use crate::runtime::storage::transcript::SessionEntry;
    use serde_json::json;

    fn run_config(directory: &Path) -> RunConfig {
        RunConfig {
            provider: "openai".parse().unwrap(),
            api: Some(ProviderApi::OpenAiResponses),
            model: "gpt-4o-mini".into(),
            api_key: "test-key".into(),
            api_key_override: None,
            base_url_override: None,
            base_url: None,
            google_cloud_project: None,
            google_cloud_location: None,
            tool_dir: directory.to_path_buf(),
            workspace_trusted: true,
            no_context_files: true,
            system_prompt: None,
            append_system_prompt: Vec::new(),
            agent_user_dir: directory.join("user-agents"),
            agent_project_dir: directory.join("project-agents"),
            request_options: Default::default(),
            thinking_selection: ThinkingSelection::Unspecified,
            permission_mode: Default::default(),
            permission_preset: None,
            sandbox_mode: None,
            approval_policy: None,
            auto_review: None,
            tool_execution_mode: Default::default(),
            mcp: Default::default(),
            scoped_models: Vec::new(),
            auto_resize_images: true,
        }
    }

    #[tokio::test]
    async fn compact_tools_load_for_the_next_request_and_survive_resume() -> Result<()> {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};

        fn response(blocks: &[Value], stop_reason: &str) -> MockResponse {
            fn event(kind: &str, value: Value) -> String {
                format!("event: {kind}\ndata: {value}\n\n")
            }
            let mut body = event(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {"id": "fixture", "type": "message", "role": "assistant",
                        "content": [], "model": "fixture", "stop_reason": null,
                        "usage": {"input_tokens": 10, "output_tokens": 0}},
                }),
            );
            for (index, block) in blocks.iter().enumerate() {
                body.push_str(&event(
                    "content_block_start",
                    json!({
                        "type": "content_block_start", "index": index, "content_block": block,
                    }),
                ));
                body.push_str(&event(
                    "content_block_stop",
                    json!({
                        "type": "content_block_stop", "index": index,
                    }),
                ));
            }
            body.push_str(&event(
                "message_delta",
                json!({
                    "type": "message_delta", "delta": {"stop_reason": stop_reason},
                    "usage": {"output_tokens": 10},
                }),
            ));
            body.push_str(&event("message_stop", json!({"type": "message_stop"})));
            MockResponse::new(200, body)
        }

        let directory = tempfile::tempdir()?;
        let store = SessionStore::project(directory.path());
        let answers = MockTransport::with_responses(vec![
            response(
                &[
                    json!({"type":"tool_use","id":"search","name":"tool_search","input":{"query":"todo"}}),
                    json!({"type":"tool_use","id":"early","name":"todo","input":{"todos":[]}}),
                ],
                "tool_use",
            ),
            response(
                &[json!({"type":"tool_use","id":"checklist","name":"todo","input":{"todos":[]}})],
                "tool_use",
            ),
            response(&[json!({"type":"text","text":"Done."})], "end_turn"),
            response(&[json!({"type":"text","text":"Found it."})], "end_turn"),
        ]);
        let mut config = run_config(directory.path());
        config.provider = "anthropic".parse()?;
        config.api = Some(ProviderApi::AnthropicMessages);
        config.model = "claude-sonnet-4-6".into();
        config.request_options.http_transport = Some(answers.clone());
        let mut session = AgentSession::create(config.clone(), store.clone())?;
        let id = session.session_id().context("saved session ID")?;
        let mut early_rejected = false;
        let mut checklist_executed = false;
        session
            .prompt("Find the checklist tool.".into(), &mut |event| {
                if let AgentEvent::ToolCallEnd {
                    id,
                    is_error,
                    content,
                    ..
                } = event
                {
                    match id.as_str() {
                        "early" => early_rejected = is_error && content.contains("not found"),
                        "checklist" => checklist_executed = !is_error,
                        _ => {}
                    }
                }
                Ok(())
            })
            .await?;
        assert!(early_rejected);
        assert!(checklist_executed);
        assert_eq!(answers.request_count(), 3);
        let tool_names = |request: &Value| {
            request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                .collect::<std::collections::BTreeSet<_>>()
        };
        let first_request = answers.request_body(0);
        assert_eq!(
            tool_names(&first_request),
            [
                "read",
                "bash",
                "edit",
                "write",
                "grep",
                "find",
                "tool_search"
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
        );
        let search = first_request["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "tool_search")
            .context("first request includes tool_search")?;
        let guide = search["description"].as_str().context("search guide")?;
        for use_case in [
            "lsp — resolve symbol definitions",
            "todo — track progress",
            "agent — parallel investigations",
            "codemode — combine tool calls",
        ] {
            assert!(guide.contains(use_case), "{guide}");
        }
        assert!(tool_names(&answers.request_body(1)).contains("todo"));
        let activated = answers.request_body(1);
        let todo = activated["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "todo")
            .unwrap();
        assert!(
            todo["description"]
                .as_str()
                .unwrap()
                .contains("full session checklist")
        );

        let mut resumed = AgentSession::resume(config, store, id)?;
        resumed.prompt("Continue.".into(), &mut |_| Ok(())).await?;
        assert!(tool_names(&answers.request_body(3)).contains("todo"));
        Ok(())
    }

    #[test]
    fn saving_a_host_task_origin_preserves_concurrent_draft_writes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = SessionStore::project(directory.path());
        let id = SessionId::new();
        let mut origin =
            AgentSession::create_with_id(run_config(directory.path()), store.clone(), id)?;
        let reader = origin.session_read_handle().unwrap();
        assert!(!store.session_path(id).exists());
        std::thread::scope(|scope| {
            let saving = scope.spawn(move || reader.persist_draft());
            origin.apply_plan_action(&json!({"action": "on"}))?;
            saving.join().expect("draft persistence thread")?;
            Ok::<_, anyhow::Error>(())
        })?;
        assert!(!store.load(id)?.entries.is_empty());
        assert!(
            AgentSession::resume(run_config(directory.path()), store, id)?
                .plan_state()
                .is_active()
        );
        Ok(())
    }

    #[test]
    fn restricted_workspace_keeps_user_context_and_skips_project_resources() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let user = directory.path().join("user");
        let project = directory.path().join("project");
        std::fs::create_dir(&user)?;
        std::fs::create_dir_all(project.join(".vanora"))?;
        std::fs::write(user.join("AGENTS.md"), "user context marker")?;
        std::fs::write(project.join("AGENTS.md"), "project context marker")?;

        let mut config = run_config(&project);
        config.no_context_files = false;
        config.agent_user_dir = user.join("agents");
        let trusted = AgentSession::new(config.clone())?;
        assert!(trusted.system_prompt.contains("user context marker"));
        assert!(trusted.system_prompt.contains("project context marker"));

        std::fs::write(
            project.join(".vanora/permissions.json"),
            "invalid project rules",
        )?;
        config.workspace_trusted = false;
        let mut restricted = AgentSession::new(config)?;
        assert!(restricted.system_prompt.contains("user context marker"));
        assert!(!restricted.system_prompt.contains("project context marker"));
        assert!(
            restricted
                .subagent_config
                .agent_project_dir
                .as_os_str()
                .is_empty()
        );
        assert!(!restricted.reload_context_files()?);
        Ok(())
    }

    #[test]
    fn task_context_starts_at_the_private_checkout() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let original = directory.path().join("project");
        let checkout = original.join(".vanora/host-tasks/task/checkout");
        let nested = checkout.join("nested");
        std::fs::create_dir_all(&nested)?;
        std::fs::write(
            original.join("AGENTS.md"),
            "original checkout context marker",
        )?;
        std::fs::write(checkout.join("AGENTS.md"), "task checkout context marker")?;
        std::fs::write(nested.join("AGENTS.md"), "nested task context marker")?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(
            original.join("AGENTS.md"),
            nested.join("AGENTS.override.md"),
        )?;

        let mut config = run_config(&nested);
        config.no_context_files = false;
        config.agent_user_dir = directory.path().join("user/agents");
        let config = config
            .with_session_defaults(SessionDefaults::default())
            .with_host_task_checkout(&checkout);
        let mut session = AgentSession::new(config)?;
        session.configure_host_task_tools();
        assert!(
            session
                .system_prompt
                .contains("task checkout context marker")
        );
        assert!(session.system_prompt.contains("nested task context marker"));
        assert!(
            !session
                .system_prompt
                .contains("original checkout context marker")
        );
        assert!(session.is_host_task());
        assert!(session.tool_workspace.lsp().is_none());
        let tools = session.tool_allowlist.as_ref().context("task tools")?;
        assert!(tools.contains("read"));
        assert!(tools.contains("write"));
        assert!(tools.contains("bash"));
        assert!(tools.contains("write_stdin"));
        assert!(!tools.contains("process"));
        Ok(())
    }

    // macOS has no workspace-write sandbox; its restricted modes resolve to read-only.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn task_file_tools_use_the_private_checkout_from_a_nested_directory() -> Result<()> {
        use crate::runtime::{model::ToolCall, tools};

        async fn file_tool(
            session: &mut AgentSession,
            name: &str,
            input: Value,
        ) -> Result<tools::ToolResult> {
            let call = ToolCall {
                id: name.to_owned(),
                name: name.to_owned(),
                input,
                arguments_error: None,
            };
            let cancellation = CancellationToken::new();
            let authorized = tools::authorize(
                &call,
                &session.tool_dir,
                &mut session.permission,
                None,
                &mut std::collections::HashSet::new(),
                &cancellation,
                None,
            )
            .await?;
            Ok(tools::execute_parallel_tool(
                authorized,
                &session.tool_dir,
                &session.tool_workspace,
                &session.command_executor,
                None,
                None,
                &session.mcp,
                &cancellation,
                None,
                &mut |_| Ok(()),
            )
            .await)
        }

        let directory = tempfile::tempdir()?;
        let original = directory.path().join("project");
        let checkout = original.join(".vanora/host-tasks/task/checkout");
        let nested = checkout.join("nested");
        std::fs::create_dir_all(&nested)?;
        let original_input = original.join("input.txt");
        std::fs::write(&original_input, "original files")?;
        std::fs::write(checkout.join("input.txt"), "verified files")?;
        std::fs::write(nested.join("input.txt"), "nested files")?;
        let mut config = run_config(&nested);
        config.sandbox_mode = Some(SandboxMode::WorkspaceWrite);
        let mut session = AgentSession::new(
            config
                .with_session_defaults(SessionDefaults::default())
                .with_host_task_checkout(&checkout),
        )?;
        session.configure_host_task_tools();

        for (path, expected) in [
            ("input.txt", "nested files"),
            ("../input.txt", "verified files"),
        ] {
            let read = file_tool(&mut session, "read", json!({"path": path})).await?;
            assert!(!read.is_error, "{}", read.content);
            assert_eq!(read.content, expected);
        }
        let read = file_tool(&mut session, "read", json!({"path": original_input})).await?;
        assert!(read.is_error, "{}", read.content);
        assert!(!read.content.contains("original files"));
        let search = file_tool(
            &mut session,
            "grep",
            json!({"path": "..", "pattern": "verified files"}),
        )
        .await?;
        assert!(!search.is_error, "{}", search.content);
        assert!(
            search.content.contains("verified files"),
            "{}",
            search.content
        );
        let search = file_tool(
            &mut session,
            "grep",
            json!({"path": original, "pattern": "original files"}),
        )
        .await?;
        assert!(search.is_error, "{}", search.content);
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&original_input, nested.join("outside.txt"))?;
            let read = file_tool(&mut session, "read", json!({"path": "outside.txt"})).await?;
            assert!(read.is_error, "{}", read.content);
        }

        let sibling = file_tool(
            &mut session,
            "write",
            json!({"path": "../result.txt", "content": "approved result"}),
        )
        .await?;
        assert!(!sibling.is_error, "{}", sibling.content);
        assert_eq!(
            std::fs::read_to_string(checkout.join("result.txt"))?,
            "approved result"
        );
        assert!(
            file_tool(
                &mut session,
                "write",
                json!({"path": original_input, "content": "overwritten"}),
            )
            .await
            .is_err()
        );
        assert_eq!(std::fs::read_to_string(original_input)?, "original files");
        Ok(())
    }

    async fn apply_pending(session: &mut AgentSession, pending: &PendingSwitchHandle) {
        apply_pending_switches(
            &mut session.provider,
            &mut session.subagent_config,
            &mut session.request_options,
            &mut session.thinking_selection,
            &mut session.configured_reasoning,
            &mut session.credential_type,
            &session.runtime_provider_overrides,
            session.persistence.as_ref(),
            &session.read_snapshot,
            &session.scoped_models,
            &mut session.auto_compaction_enabled,
            &mut session.auto_retry_enabled,
            pending,
            &mut |_| Ok(()),
        )
        .await
        .unwrap();
    }

    fn last_entry(
        snapshot: &crate::runtime::storage::transcript::SessionSnapshot,
        kind: &str,
    ) -> Value {
        snapshot
            .active_branch()
            .unwrap()
            .into_iter()
            .rev()
            .find(|entry| entry.kind == kind)
            .unwrap_or_else(|| panic!("missing {kind} entry"))
            .data
            .clone()
    }

    #[tokio::test]
    async fn plugin_commands_are_listed_and_executed() {
        let directory = tempfile::tempdir().unwrap();
        let mut spec = crate::wasm_host::component_builder::ScriptedPluginSpec::new();
        spec.activate = crate::wasm_host::component_builder::ScriptedAction::ok(
            json!({
                "commands": [{
                    "name": "hello",
                    "description": "Say hello",
                    "argumentHint": "<name>"
                }]
            })
            .to_string(),
        );
        spec.commands.insert(
            "hello".to_owned(),
            crate::wasm_host::component_builder::ScriptedAction::ok(
                json!({ "prompt": "Handled Ada" }).to_string(),
            ),
        );
        let wasm =
            crate::wasm_host::component_builder::build_json_scripted_component(&spec).unwrap();
        std::fs::write(directory.path().join("plugin.wasm"), wasm).unwrap();
        let manifest: plugins::PluginManifest = serde_json::from_value(json!({
            "apiVersion": 2,
            "id": "cli-plugin",
            "version": "0.1.0",
            "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
        }))
        .unwrap();
        let mut manager = plugins::PluginManager::empty();
        manager
            .load_plugin(manifest, directory.path().to_path_buf())
            .await
            .unwrap();

        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        session.set_plugins(Arc::new(manager));

        let metadata = session.queue.prompt_command_metadata(false);
        let commands = metadata["commands"].as_array().unwrap();
        assert!(commands.iter().any(|command| {
            command["name"] == "hello"
                && command["source"] == "plugin"
                && command["argumentHint"] == "<name>"
        }));

        let prompt = session
            .try_plugin_command("/hello Ada".to_owned())
            .await
            .unwrap();
        assert_eq!(prompt.as_deref(), Some("Handled Ada"));

        let unknown = session
            .try_plugin_command("/missing Ada".to_owned())
            .await
            .unwrap();
        assert_eq!(unknown.as_deref(), Some("/missing Ada"));
    }

    #[tokio::test]
    async fn plugin_actions_read_session_settings() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        session.set_settings(Arc::new(VanoraSettings {
            default_model: Some("model-x".to_owned()),
            ..VanoraSettings::default()
        }));
        let actions = session.plugin_actions(&CancellationToken::new());
        let value = actions
            .call(
                "settings.get",
                json!({"key": "defaultModel"}),
                &plugins::PluginPermissions::default(),
            )
            .await
            .unwrap();
        assert_eq!(value, json!("model-x"));
    }

    #[test]
    fn ephemeral_sessions_reject_goal_actions() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        let error = session
            .apply_goal_action(&json!({"action": "set", "objective": "Ephemeral work"}))
            .expect_err("an ephemeral session cannot persist a goal");
        assert!(error.to_string().contains("persisted session"), "{error:#}");
        assert!(session.goal_state().current().is_none());
    }

    #[test]
    fn configured_goal_budget_cap_limits_frontend_edits() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let mut session = AgentSession::create(run_config(directory.path()), store).unwrap();
        session.set_settings(Arc::new(VanoraSettings {
            max_goal_token_budget: Some(5000),
            ..VanoraSettings::default()
        }));
        let error = session
            .apply_goal_action(&json!({
                "action": "set",
                "objective": "Too expensive",
                "token_budget": 5001
            }))
            .expect_err("budget above the configured cap must be rejected");
        assert!(
            error.to_string().contains("configured maximum of 5000"),
            "{error:#}"
        );
        session
            .apply_goal_action(&json!({
                "action": "set",
                "objective": "Use configured default"
            }))
            .expect("omitted budget uses the configured maximum");
        assert_eq!(
            session.goal_state().current().unwrap().token_budget,
            Some(5000)
        );
        session
            .apply_goal_action(&json!({"action":"edit", "token_budget": 20}))
            .unwrap();
        session
            .apply_goal_action(&json!({"action":"edit", "token_budget": null}))
            .unwrap();
        assert_eq!(
            session.goal_state().current().unwrap().token_budget,
            Some(5000)
        );
        let error = session
            .apply_goal_action(&json!({"action": "edit", "token_budget": 5001}))
            .expect_err("edit above the configured cap must be rejected");
        assert!(
            error.to_string().contains("configured maximum of 5000"),
            "{error:#}"
        );
    }

    #[test]
    fn image_auto_resize_defaults_on_and_can_be_toggled() {
        let directory = tempfile::tempdir().unwrap();
        let session = AgentSession::new(run_config(directory.path())).unwrap();
        assert!(session.auto_resize_images());

        session.set_auto_resize_images(false);
        assert!(!session.auto_resize_images());

        session.set_auto_resize_images(true);
        assert!(session.auto_resize_images());
    }

    #[test]
    fn context_usage_reuses_the_estimate_until_messages_change() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();

        let first = session
            .context_usage()
            .expect("the model has a context window");
        assert_eq!(first["tokens"], 0);
        assert_eq!(first["percent"], 0.0);
        assert_eq!(session.context_usage_computation_count(), 0);
        assert_eq!(session.context_usage(), Some(first.clone()));
        assert_eq!(session.context_usage_computation_count(), 0);

        session.messages.push(model::Message::UserAt {
            text: "a message after the cached estimate".to_owned(),
            timestamp: 1,
            author: None,
            room_class: None,
        });
        let updated = session.context_usage().expect("usage after the message");
        assert_eq!(session.context_usage_computation_count(), 1);
        assert_ne!(updated["tokens"], first["tokens"]);
        assert_eq!(session.context_usage(), Some(updated));
        assert_eq!(session.context_usage_computation_count(), 1);
    }

    /// An Anthropic stream that answers `text`.
    fn anthropic_text_response(text: &str) -> Vec<u8> {
        let sse =
            |event: &str, data: serde_json::Value| format!("event: {event}\ndata: {data}\n\n");
        [
            sse(
                "message_start",
                json!({
                    "type": "message_start",
                    "message": {
                        "id": "msg_context", "type": "message", "role": "assistant",
                        "content": [], "model": "claude-sonnet-4-5", "stop_reason": null,
                        "usage": {"input_tokens": 1, "output_tokens": 0}
                    }
                }),
            ),
            sse(
                "content_block_start",
                json!({"type": "content_block_start", "index": 0,
                       "content_block": {"type": "text", "text": ""}}),
            ),
            sse(
                "content_block_delta",
                json!({"type": "content_block_delta", "index": 0,
                       "delta": {"type": "text_delta", "text": text}}),
            ),
            sse(
                "content_block_stop",
                json!({"type": "content_block_stop", "index": 0}),
            ),
            sse(
                "message_delta",
                json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                       "usage": {"output_tokens": 1}}),
            ),
            sse("message_stop", json!({"type": "message_stop"})),
        ]
        .concat()
        .into_bytes()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_undo_and_redo_restore_bash_through_agent_session() -> Result<()> {
        use crate::protocol::{UndoDirection, UndoOptions, UndoReply};
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};

        let directory = tempfile::tempdir()?;
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(directory.path())
                .status()?
                .success()
        );
        std::fs::write(directory.path().join("old.txt"), "before")?;
        let stream = [
            json!({"type": "message_start", "message": {
                "id": "msg_bash", "type": "message", "role": "assistant", "content": [],
                "model": "claude-sonnet-4-5", "stop_reason": null,
                "usage": {"input_tokens": 1, "output_tokens": 0}
            }}),
            json!({"type":"content_block_start","index":0,"content_block":{
                "type":"tool_use","id":"bash-1","name":"bash","input":{
                    "command":"rm old.txt && printf 'created' > new.txt"
                }
            }}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ].into_iter().map(|event| format!("event: {}\ndata: {event}\n\n", event["type"].as_str().unwrap()))
            .collect::<String>();
        let mut config = run_config(directory.path());
        config.provider = "anthropic".parse()?;
        config.api = Some(ProviderApi::AnthropicMessages);
        config.model = "claude-sonnet-4-5".into();
        config.sandbox_mode = Some(crate::runtime::permissions::SandboxMode::DangerFullAccess);
        config.approval_policy = Some(crate::runtime::permissions::ApprovalPolicy::Never);
        config.request_options.http_transport = Some(MockTransport::with_responses(vec![
            MockResponse::new(200, stream),
            MockResponse::new(200, anthropic_text_response("Changed files")),
        ]));
        let store = SessionStore::project(directory.path());
        let mut session = AgentSession::create(config.clone(), store.clone())?;
        let id = session.session_id().context("session id")?;
        session
            .prompt("Change files with Bash".to_owned(), &mut |_| Ok(()))
            .await?;
        assert_eq!(
            std::fs::read_to_string(directory.path().join("new.txt"))?,
            "created"
        );
        assert!(!directory.path().join("old.txt").exists());
        assert!(matches!(
            session.undo_or_redo(UndoDirection::Undo, UndoOptions::default()).await?,
            UndoReply::Applied { rounds: 1, files: 2, prompt: Some(prompt) } if prompt.text == "Change files with Bash"
        ));
        assert_eq!(
            std::fs::read_to_string(directory.path().join("old.txt"))?,
            "before"
        );
        assert!(!directory.path().join("new.txt").exists());
        drop(session);

        let mut session = AgentSession::resume(config, store, id)?;
        assert!(matches!(
            session
                .undo_or_redo(UndoDirection::Redo, UndoOptions::default())
                .await?,
            UndoReply::Applied {
                rounds: 1,
                files: 2,
                ..
            }
        ));
        assert_eq!(
            std::fs::read_to_string(directory.path().join("new.txt"))?,
            "created"
        );
        assert!(!directory.path().join("old.txt").exists());
        Ok(())
    }

    #[tokio::test]
    async fn compaction_uses_the_request_models_window_outside_the_global_catalog() -> Result<()> {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};
        use crate::runtime::model::Message;

        let directory = tempfile::tempdir()?;
        let path = directory.path().join("models.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "providers": { "private-fixture": {
                    "api": "anthropic-messages",
                    "baseUrl": "http://127.0.0.1:9",
                    "models": [{ "id": "private-model", "contextWindow": 512, "maxTokens": 64 }]
                }}
            }))?,
        )?;
        let mut config = run_config(directory.path());
        config.provider = ModelConfig::load(Some(path))?
            .provider_kind("private-fixture")?
            .expect("private fixture provider");
        config.api = None;
        config.model = "private-model".to_owned();
        let transport = MockTransport::with_responses(
            ["Manual checkpoint", "Automatic checkpoint", "Done"]
                .map(|text| MockResponse::new(200, anthropic_text_response(text)))
                .into(),
        );
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::new(config)?;
        session.set_compaction_trigger_percent(Some(50));
        session.compaction_settings = agent::CompactionSettings {
            reserve_tokens: 64,
            keep_recent_tokens: 1,
        };
        assert_eq!(session.context_usage().unwrap()["contextWindow"], 512);
        assert_eq!(session.model_info()?["contextWindow"], 512);
        session.messages = vec![
            Message::User("Earlier turn".to_owned()),
            Message::User("Keep this turn".to_owned()),
        ];
        let manual = session.compact(None).await?;
        assert_eq!(manual.summary.as_deref(), Some("Manual checkpoint"));
        assert!(manual.tokens_before < 448);

        let mut automatic = None;
        session
            .prompt("Continue. ".repeat(128), &mut |event| {
                if let AgentEvent::CompactionEnd {
                    reason: CompactionReason::Threshold,
                    result: Some(result),
                    ..
                } = event
                {
                    automatic = Some(result);
                }
                Ok(())
            })
            .await?;
        let automatic = automatic.expect("threshold compaction");
        assert_eq!(automatic.summary.as_deref(), Some("Automatic checkpoint"));
        assert!((256..=448).contains(&automatic.tokens_before));
        assert_eq!(transport.request_count(), 3);
        Ok(())
    }

    #[tokio::test]
    async fn vanora_gpt_compacts_inline_and_replays_the_saved_checkpoint() -> Result<()> {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};

        fn text(value: &str) -> Value {
            json!({"type": "message", "role": "assistant", "content": [
                {"type": "output_text", "text": value, "annotations": []}
            ]})
        }

        fn response(id: &str, output: Vec<Value>) -> MockResponse {
            let mut wire = String::new();
            for (index, item) in output.iter().enumerate() {
                let event = json!({"type": "response.output_item.done", "output_index": index, "item": item});
                wire.push_str(&format!("data: {event}\n\n"));
            }
            let mut done = json!({"type": "response.completed", "response": {
                "id": id, "status": "completed", "output": output,
            }});
            if id == "resp_inline" {
                // The server can report the original input size after compacting it.
                done["response"]["usage"] = json!({"input_tokens": 4200, "output_tokens": 15});
            }
            wire.push_str(&format!("data: {done}\n\n"));
            MockResponse::new(200, wire)
        }

        let directory = tempfile::tempdir()?;
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.provider = "vanora".parse()?;
        config.model = "gpt-fixture".to_owned();
        config.base_url = Some("http://127.0.0.1:9/v1".to_owned());
        let inline = json!({"type": "compaction", "encrypted_content": "inline-fixture"});
        let explicit = json!({"type": "compaction", "encrypted_content": "explicit-fixture"});
        let transport = MockTransport::with_responses(vec![
            response(
                "resp_inline",
                vec![
                    text("Superseded text"),
                    inline.clone(),
                    text("Retained suffix"),
                ],
            ),
            response("resp_next", vec![text("Continued")]),
            response("resp_explicit", vec![explicit.clone()]),
            response("resp_after", vec![text("Continued again")]),
            MockResponse::new(
                400,
                r#"{"error":{"message":"Unsupported parameter: context_management"}}"#,
            ),
            response("resp_fallback", vec![text("Retried")]),
            response("resp_compat", vec![text("Continued without it")]),
        ]);
        config.request_options.http_transport = Some(transport.clone());
        let mut models = crate::runtime::model_catalog::parse_provider_catalog(
            "vanora",
            json!({"models": [{
                "id": "gpt-fixture", "api": "openai-responses", "contextWindow": 4000, "maxTokens": 64,
            }]}),
        )?;
        let model = models.pop().expect("fixture model");
        let provider = || {
            provider::ProviderClient::new_with_model_record(
                config.provider.clone(),
                config.api,
                (&config.model, Some(model.clone())),
                config.api_key.clone(),
                config.base_url.clone(),
                None,
                None,
            )
        };
        let mut session = AgentSession::create(config.clone(), store.clone())?;
        session.provider = provider()?;
        session.set_compaction_trigger_percent(Some(50));
        let mut compacted = false;
        session
            .prompt("Input covered by compaction".to_owned(), &mut |event| {
                compacted |= matches!(
                    event,
                    AgentEvent::CompactionEnd {
                        result: Some(_),
                        ..
                    }
                );
                Ok(())
            })
            .await?;
        assert!(compacted);
        assert_eq!(transport.request_count(), 1);
        assert_eq!(
            transport.request_body(0)["context_management"],
            json!([
                {"type": "compaction", "compact_threshold": 1999}
            ])
        );

        let id = session.session_id().expect("saved session");
        drop(session);
        let mut session = AgentSession::resume(config.clone(), store, id)?;
        session.provider = provider()?;
        session.set_auto_compaction_enabled(false)?;
        session
            .prompt("Continue after resume".to_owned(), &mut |_| Ok(()))
            .await?;
        let second = transport.request_body(1);
        assert!(second.get("context_management").is_none());
        assert!(second["input"].as_array().unwrap().contains(&inline));
        let replay = second["input"].to_string();
        assert!(replay.contains("Retained suffix"));
        assert!(!replay.contains("Superseded text"));
        assert!(!replay.contains("Input covered by compaction"));

        session.compact(None).await?;
        let request = transport.request_body(2);
        assert!(request.get("context_management").is_none());
        assert_eq!(
            request["input"].as_array().unwrap().last(),
            Some(&json!({"type": "compaction_trigger"}))
        );
        session
            .prompt("Continue after manual compaction".to_owned(), &mut |_| {
                Ok(())
            })
            .await?;
        let last = transport.request_body(3);
        assert!(last["input"].as_array().unwrap().contains(&explicit));
        assert!(!last["input"].as_array().unwrap().contains(&inline));
        assert_eq!(transport.request_count(), 4);

        session.set_auto_compaction_enabled(true)?;
        session.set_compaction_trigger_percent(Some(50));
        session
            .prompt("Try the gateway".to_owned(), &mut |_| Ok(()))
            .await?;
        let rejected = transport.request_body(4);
        let retried = transport.request_body(5);
        assert!(rejected.get("context_management").is_some());
        assert!(retried.get("context_management").is_none());
        session
            .prompt("Continue on this connection".to_owned(), &mut |_| Ok(()))
            .await?;
        let next = transport.request_body(6);
        assert!(next.get("context_management").is_none());
        assert_eq!(transport.request_count(), 7);
        Ok(())
    }

    #[tokio::test]
    async fn a_run_reports_its_context_usage_before_the_response() {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};

        let directory = tempfile::tempdir().unwrap();
        let transport: Arc<dyn crate::runtime::provider::ProviderTransport> =
            MockTransport::with_responses(vec![MockResponse::new(
                200,
                anthropic_text_response("Done."),
            )]);
        let mut config = run_config(directory.path());
        config.provider = "anthropic".parse().unwrap();
        config.api = None;
        config.model = "claude-sonnet-4-5".into();
        config.request_options = ProviderRequestOptions {
            http_transport: Some(transport),
            ..Default::default()
        };
        let mut session = AgentSession::new(config).unwrap();
        let context_window = session
            .current_model_record()
            .unwrap()
            .expect("a catalog model")
            .context_window;
        let mut events = Vec::new();
        session
            .prompt("Summarize the parser.".to_owned(), &mut |event| {
                events.push(event);
                Ok(())
            })
            .await
            .unwrap();

        // The turn reports the context its request carries before the response arrives.
        let usage = events
            .iter()
            .position(|event| matches!(event, AgentEvent::ContextUsage { .. }))
            .expect("the run reports its context usage");
        let text = events
            .iter()
            .position(|event| matches!(event, AgentEvent::TextDelta { .. }))
            .expect("the response streams");
        assert!(usage < text, "{events:?}");
        let AgentEvent::ContextUsage {
            tokens,
            context_window: reported_window,
        } = &events[usage]
        else {
            unreachable!()
        };
        assert_eq!(*reported_window, context_window);
        assert!(*tokens > 0, "the prompt and the instructions count");
    }

    #[tokio::test]
    async fn full_access_sessions_read_outside_the_workspace() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().join("workspace");
        std::fs::create_dir(&root).unwrap();
        let outside = directory.path().join("outside.txt");
        std::fs::write(&outside, "outside").unwrap();
        let outside = outside.to_string_lossy().into_owned();

        let mut config = run_config(&root);
        config.permission_preset = Some(PermissionPreset::FullAccess);
        let full = AgentSession::new(config).unwrap();
        assert!(full.tool_workspace.resolve_for_read(&outside).await.is_ok());

        assert!(full.permission.file_access().write_outside);

        // Reads follow the sandbox's read view, which sees the host read-only,
        // so only writes stay inside the workspace boundary.
        let mut confined_config = run_config(&root);
        confined_config.permission_preset = Some(PermissionPreset::AskForApproval);
        let confined = AgentSession::new(confined_config).unwrap();
        assert!(
            confined
                .tool_workspace
                .resolve_for_read(&outside)
                .await
                .is_ok()
        );
        // On-request can grant an outside write at the moment it is asked for, unless the
        // platform has no workspace-write sandbox (macOS falls back to read-only).
        assert_eq!(
            confined.permission.file_access().write_outside,
            !cfg!(target_os = "macos")
        );

        // `never` has no mechanism to grant one, so the workspace boundary holds.
        let mut never_config = run_config(&root);
        never_config.sandbox_mode = Some(SandboxMode::WorkspaceWrite);
        never_config.approval_policy = Some(crate::runtime::permissions::ApprovalPolicy::Never);
        let never = AgentSession::new(never_config).unwrap();
        assert!(!never.permission.file_access().write_outside);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_requires_explicit_full_access_for_local_shell() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = run_config(directory.path());
        config.permission_mode = PermissionMode::startup_default();
        let mut session = AgentSession::new(config)?;
        assert_eq!(session.permission_axes(), PermissionPreset::ReadOnly.axes());

        let approval = crate::runtime::permissions::ApprovalPolicy::UnlessTrusted;
        session.set_permission_axes(crate::runtime::permissions::PermissionAxes::new(
            SandboxMode::WorkspaceWrite,
            approval,
        ))?;
        assert_eq!(session.sandbox_mode(), SandboxMode::ReadOnly);
        assert_eq!(session.approval_policy(), approval);

        session.set_permission_preset(PermissionPreset::ReadOnly)?;
        assert!(session.command_executor.sandbox_refusal().is_some());
        assert!(!session.command_executor.awaits_sandbox());

        let live = session.begin_live_permissions();
        let (preset, axes) = live.update(|_| PermissionPreset::ApproveForMe.axes())?;
        assert_eq!(preset, PermissionPreset::Custom);
        assert_eq!(axes.sandbox_mode, SandboxMode::ReadOnly);
        assert!(axes.auto_review);
        session.finish_live_permissions();
        assert!(session.command_executor.sandbox_refusal().is_some());

        session.set_permission_preset(PermissionPreset::FullAccess)?;
        let output = session
            .rpc_bash_execution_handle()
            .start("printf 'macOS local shell'", false)
            .execute_and_record(&mut |_| Ok(()))
            .await?;
        assert_eq!(output.output.trim(), "macOS local shell");
        Ok(())
    }

    #[test]
    fn run_config_disables_image_auto_resize_at_construction() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.auto_resize_images = false;

        let session = AgentSession::new(config).unwrap();
        assert!(!session.auto_resize_images());
    }

    #[test]
    fn set_preferred_transport_applies_to_later_requests() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        assert_eq!(session.request_options.transport, None);

        session.set_preferred_transport(PreferredTransport::WebsocketCached);

        assert_eq!(
            session.request_options.transport,
            Some(PreferredTransport::WebsocketCached)
        );
    }

    #[test]
    fn set_install_telemetry_updates_the_request_attribution() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        assert!(session.request_options.identity.is_none());

        session.set_install_telemetry(true);
        assert_eq!(
            session
                .request_options
                .identity
                .as_ref()
                .and_then(|identity| identity.attribution.clone()),
            Some(crate::runtime::provider::request::vanora_client_attribution())
        );

        session.set_install_telemetry(false);
        assert_eq!(
            session
                .request_options
                .identity
                .as_ref()
                .and_then(|identity| identity.attribution.as_ref()),
            None
        );

        let explicit = ClientAttribution {
            name: "acme".to_owned(),
            url: "https://acme.test".to_owned(),
            categories: None,
        };
        session.request_options.identity = Some(ClientIdentity {
            attribution: Some(explicit.clone()),
            ..ClientIdentity::default()
        });
        session.set_install_telemetry(false);
        assert_eq!(
            session.request_options.identity,
            Some(ClientIdentity {
                attribution: Some(explicit),
                ..ClientIdentity::default()
            })
        );
    }

    #[test]
    fn new_session_defers_its_file_until_the_first_user_message() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let store = SessionStore::project(&root);
        let session = AgentSession::create(run_config(&root), store.clone()).unwrap();
        let id = session.session_id().unwrap();

        assert!(!store.session_path(id).exists());
        assert!(
            session
                .session_read_handle()
                .unwrap()
                .session_file()
                .is_none()
        );
        assert_eq!(session.session_stats().user_messages, 0);

        let message = model::Message::UserAt {
            text: "first prompt".to_owned(),
            timestamp: 1,
            author: None,
            room_class: None,
        };
        let entry = append_session_entry_with_trigger(
            session.persistence.as_ref(),
            &session.read_snapshot,
            "message",
            serde_json::to_value(&message).unwrap(),
            true,
        )
        .unwrap();

        assert!(store.session_path(id).exists());
        let snapshot = store.load(id).unwrap();
        assert_eq!(snapshot.entries.len(), 1);
        assert_eq!(snapshot.entries[0].id, entry.id);
        assert_eq!(snapshot.entries[0].kind, "message");
        assert_eq!(
            session
                .session_read_handle()
                .unwrap()
                .session_file()
                .as_deref(),
            Some(store.session_path(id).as_path())
        );
    }

    #[test]
    fn frontend_goal_actions_persist_and_accept_objective_keys() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let mut session =
            AgentSession::create(run_config(directory.path()), store.clone()).unwrap();
        assert!(session.goal_state().current().is_none());

        let result = session
            .apply_goal_action(&json!({
                "action": "set",
                "objective": "Migrate the database"
            }))
            .unwrap();
        assert!(result.message.contains("Migrate the database"));
        assert_eq!(
            session.goal_state().current().unwrap().title,
            "Migrate the database"
        );
        let snapshot = session.session_read_handle().unwrap().load_flat().unwrap();
        assert_eq!(snapshot.goal["goal"]["title"], "Migrate the database");

        // A goal set before any conversation is recoverable from the on-disk session.
        let stored = store.load(session.session_id().unwrap()).unwrap();
        assert_eq!(stored.entries.last().unwrap().kind, "goal_state");
        assert_eq!(
            stored.entries.last().unwrap().data["goal"]["title"],
            "Migrate the database"
        );

        // A second goal requires confirmation while the first one is unfinished.
        let error = session
            .apply_goal_action(&json!({"action": "set", "objective": "Replace it"}))
            .unwrap_err();
        assert!(error.to_string().contains("unfinished goal"), "{error:#}");
        assert_eq!(
            session.goal_state().current().unwrap().title,
            "Migrate the database"
        );

        // `edit` keeps the goal identity and replaces only the objective.
        let first_id = session.goal_state().current().unwrap().id;
        let edited = session
            .apply_goal_action(
                &json!({"action": "edit", "objective": "Migrate and verify the database"}),
            )
            .unwrap();
        assert!(edited.message.contains("objective updated"), "{edited:?}");
        assert_eq!(session.goal_state().current().unwrap().id, first_id);
        assert_eq!(
            session.goal_state().current().unwrap().title,
            "Migrate and verify the database"
        );

        // `edit` also raises or clears the limits without touching the objective.
        let budgeted = session
            .apply_goal_action(&json!({
                "action": "edit",
                "token_budget": 5000,
                "automatic_turn_limit": 20
            }))
            .unwrap();
        assert!(
            budgeted.message.contains("token budget set to 5000"),
            "{budgeted:?}"
        );
        let goal = session.goal_state().current().unwrap();
        assert_eq!(goal.token_budget, Some(5000));
        assert_eq!(goal.automatic_turn_limit, Some(20));
        assert_eq!(goal.title, "Migrate and verify the database");
        session
            .apply_goal_action(&json!({"action": "edit", "token_budget": null}))
            .unwrap();
        assert_eq!(session.goal_state().current().unwrap().token_budget, None);

        let error = session
            .apply_goal_action(&json!({"action": "edit", "objective": "  "}))
            .unwrap_err();
        assert!(
            error.to_string().contains("requires an objective"),
            "{error:#}"
        );

        // Editing a paused goal keeps it paused.
        session
            .apply_goal_action(&json!({"action": "pause"}))
            .unwrap();
        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Paused
        );
        session
            .apply_goal_action(&json!({"action": "edit", "objective": "Paused objective"}))
            .unwrap();
        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Paused
        );
        session
            .apply_goal_action(&json!({"action": "resume"}))
            .unwrap();
        assert_eq!(
            session.goal_state().current().unwrap().status,
            GoalStatus::Active
        );

        // A completed goal can be replaced by a new one.
        session
            .apply_goal_action(&json!({"action": "complete", "evidence": "checked"}))
            .unwrap();
        let replacement = session
            .apply_goal_action(&json!({"action": "set", "objective": "Next objective"}))
            .unwrap();
        assert!(replacement.message.contains("Next objective"));
        assert_ne!(session.goal_state().current().unwrap().id, first_id);

        session
            .apply_goal_action(&json!({"action": "clear"}))
            .unwrap();
        assert!(session.goal_state().current().is_none());
        session
            .apply_goal_action(&json!({"action":"clear"}))
            .expect("clearing an empty goal is idempotent");
        let error = session
            .apply_goal_action(&json!({"action": "edit", "objective": "Nothing to edit"}))
            .unwrap_err();
        assert!(error.to_string().contains("no current goal"), "{error:#}");

        let error = session
            .apply_goal_action(&json!({"action": "set", "objective": ""}))
            .unwrap_err();
        assert!(error.to_string().contains("title"), "{error:#}");

        let snapshot = session.session_read_handle().unwrap().load_flat().unwrap();
        assert_eq!(snapshot.goal["goal"], Value::Null);
    }

    fn assert_runtime_settings(session: &AgentSession, expected: SessionDefaults) {
        let queue = session.queue_handle().snapshot();
        assert_eq!(queue.steering_mode, expected.steering_mode);
        assert_eq!(queue.follow_up_mode, expected.follow_up_mode);
        assert_eq!(
            session.auto_compaction_enabled(),
            expected.auto_compaction_enabled
        );
        assert_eq!(session.auto_retry_enabled(), expected.auto_retry_enabled);
        assert_eq!(
            session.retry_policy,
            agent::RetryPolicy {
                max_retries: expected.retry_max_retries,
                base_delay_ms: expected.retry_base_delay_ms,
                max_agent_delay_ms: expected.retry_max_agent_delay_ms,
            }
        );
        assert_eq!(
            session.compaction_settings,
            agent::CompactionSettings {
                reserve_tokens: expected.compaction_reserve_tokens,
                keep_recent_tokens: expected.compaction_keep_recent_tokens,
            }
        );
        let snapshot = session.session_read_handle().unwrap().load_flat().unwrap();
        assert_eq!(
            snapshot.auto_compaction_enabled,
            expected.auto_compaction_enabled
        );
        assert_eq!(snapshot.auto_retry_enabled, expected.auto_retry_enabled);
    }

    #[test]
    fn plan_actions_persist_and_resume_with_the_previous_preset() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::ApproveForMe);
        let starting = PermissionPreset::ApproveForMe.axes().for_host();
        let planning = crate::runtime::permissions::PermissionAxes {
            sandbox_mode: SandboxMode::ReadOnly,
            ..starting
        }
        .matching_preset();
        let mut session =
            AgentSession::create_with_id(config.clone(), store.clone(), SessionId::new()).unwrap();
        session.persist_pending_for_test().unwrap();
        assert!(!session.plan_state().is_active());
        assert_eq!(session.permission_preset(), starting.matching_preset());

        session.apply_plan_action(&json!({"action": "on"})).unwrap();
        assert!(session.plan_state().is_active());
        assert_eq!(session.permission_preset(), planning);
        session
            .apply_plan_action(&json!({"action": "set", "plan": "1. Add the gate"}))
            .unwrap();
        assert_eq!(session.plan_state().plan(), Some("1. Add the gate"));
        let id = session.session_id().unwrap();
        drop(session);

        let mut resumed = AgentSession::resume(config, store.clone(), id).unwrap();
        assert!(resumed.plan_state().is_active());
        assert_eq!(resumed.plan_state().plan(), Some("1. Add the gate"));
        assert_eq!(resumed.permission_preset(), planning);
        assert_eq!(
            resumed.sandbox_mode(),
            SandboxMode::ReadOnly,
            "the active plan still narrows the sandbox"
        );

        resumed
            .apply_plan_action(&json!({"action": "off"}))
            .unwrap();
        assert_eq!(resumed.permission_preset(), starting.matching_preset());

        // A persisted inactive plan must not keep a session in read-only mode
        // after it is resumed.
        let mut inactive_config = run_config(directory.path());
        inactive_config.permission_preset = Some(PermissionPreset::ApproveForMe);
        let mut inactive =
            AgentSession::create_with_id(inactive_config.clone(), store.clone(), SessionId::new())
                .unwrap();
        inactive.persist_pending_for_test().unwrap();
        inactive
            .apply_plan_action(&json!({"action": "on"}))
            .unwrap();
        inactive
            .apply_plan_action(&json!({"action": "off"}))
            .unwrap();
        let inactive_id = inactive.session_id().unwrap();
        drop(inactive);
        let resumed_inactive = AgentSession::resume(inactive_config, store, inactive_id).unwrap();
        assert!(!resumed_inactive.plan_state().is_active());
        assert_eq!(
            resumed_inactive.permission_preset(),
            starting.matching_preset()
        );
    }

    #[test]
    fn legacy_plan_state_resumes_without_a_permission_state() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::AskForApproval);
        let session =
            AgentSession::create_with_id(config.clone(), store.clone(), SessionId::new()).unwrap();
        session.persist_pending_for_test().unwrap();
        let id = session.session_id().unwrap();
        drop(session);
        // Sessions written before the previous sandbox mode was recorded keep
        // only the preset the plan narrowed.
        store
            .append(
                id,
                "plan_state",
                json!({"active": true, "previousPreset": "ask-for-approval"}),
            )
            .unwrap();

        let mut resumed = AgentSession::resume(config, store, id).unwrap();
        assert!(resumed.plan_state().is_active());
        assert_eq!(resumed.sandbox_mode(), SandboxMode::ReadOnly);

        resumed
            .apply_plan_action(&json!({"action": "off"}))
            .unwrap();
        assert_eq!(
            resumed.permission_axes(),
            PermissionPreset::AskForApproval.axes().for_host()
        );
    }

    #[test]
    fn plan_actions_switch_the_command_executor_sandbox_mode() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::AskForApproval);
        let starting = PermissionPreset::AskForApproval.axes().for_host();
        let mut session = AgentSession::new(config).unwrap();
        assert_eq!(session.permission_axes(), starting);
        assert_eq!(session.command_executor_sandbox_mode, starting.sandbox_mode);

        session.apply_plan_action(&json!({"action": "on"})).unwrap();
        assert_eq!(
            session.permission_axes(),
            crate::runtime::permissions::PermissionAxes {
                sandbox_mode: SandboxMode::ReadOnly,
                ..starting
            }
        );
        assert_eq!(
            session.permission.effective_sandbox_mode(),
            SandboxMode::ReadOnly
        );
        assert_eq!(session.command_executor_sandbox_mode, SandboxMode::ReadOnly);

        session
            .apply_plan_action(&json!({"action": "off"}))
            .unwrap();
        assert_eq!(session.permission_axes(), starting);
        assert_eq!(session.command_executor_sandbox_mode, starting.sandbox_mode);
    }

    #[test]
    fn permission_axes_persist_and_resume_over_the_starting_preset() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::ReadOnly);
        let mut session =
            AgentSession::create_with_id(config, store.clone(), SessionId::new()).unwrap();
        session.persist_pending_for_test().unwrap();
        let requested = crate::runtime::permissions::PermissionAxes::new(
            SandboxMode::WorkspaceWrite,
            crate::runtime::permissions::ApprovalPolicy::Never,
        );
        session.set_permission_axes(requested).unwrap();
        let id = session.session_id().unwrap();
        drop(session);

        // A different starting preset must not overwrite the recorded axes.
        let mut resume_config = run_config(directory.path());
        resume_config.permission_preset = Some(PermissionPreset::FullAccess);
        let resumed = AgentSession::resume(resume_config, store, id).unwrap();
        assert_eq!(resumed.permission_axes(), requested.for_host());
    }

    #[test]
    fn set_permission_preset_switches_the_executor_sandbox_mode() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::AskForApproval);
        let mut session = AgentSession::new(config).unwrap();

        session
            .set_permission_preset(PermissionPreset::ReadOnly)
            .unwrap();
        assert_eq!(session.permission_preset(), PermissionPreset::ReadOnly);
        assert_eq!(session.permission_mode, PermissionMode::ReadOnly);
        assert_eq!(session.command_executor_sandbox_mode, SandboxMode::ReadOnly);

        session
            .set_permission_preset(PermissionPreset::FullAccess)
            .unwrap();
        assert_eq!(session.permission_preset(), PermissionPreset::FullAccess);
        assert_eq!(session.permission_mode, PermissionMode::Allow);
        assert_eq!(
            session.command_executor_sandbox_mode,
            SandboxMode::DangerFullAccess
        );
    }

    #[test]
    fn live_permission_changes_retire_old_grants_before_an_operation_finishes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = SessionStore::project(directory.path());
        let id = SessionId::new();
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::FullAccess);
        let mut session = AgentSession::create_with_id(config.clone(), store.clone(), id)?;
        let previous = session.permission.approval_lifetime.clone();
        session.session_allowed_tools.insert("approved".to_owned());
        let control = session.begin_live_permissions();

        let (preset, _) = control.update(|_| PermissionPreset::ReadOnly.axes())?;
        assert_eq!(preset, PermissionPreset::ReadOnly);
        assert!(previous.is_cancelled());
        assert!(control.refresh(&mut session.permission, &mut session.session_allowed_tools));
        assert!(session.session_allowed_tools.is_empty());
        assert_eq!(session.permission_preset(), PermissionPreset::ReadOnly);

        session.finish_live_permissions();
        assert!(
            control
                .update(|_| PermissionPreset::FullAccess.axes())
                .is_err()
        );
        assert_eq!(session.command_executor_sandbox_mode, SandboxMode::ReadOnly);
        session.session_read_handle().unwrap().persist_draft()?;
        let resumed = AgentSession::resume(config, store, id)?;
        assert_eq!(resumed.permission_preset(), PermissionPreset::ReadOnly);
        Ok(())
    }

    #[test]
    fn permission_grants_survive_no_ops_and_expire_on_effective_changes() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::ReadOnly);
        let mut session = AgentSession::new(config).unwrap();
        let axes = session.permission_axes();
        let outside_plan = session.permission.approval_lifetime.clone();
        session.session_allowed_tools.insert("approved".to_owned());

        session.set_permission_axes(axes).unwrap();
        session
            .apply_plan_action(&json!({"action": "off"}))
            .unwrap();
        assert!(!outside_plan.is_cancelled());
        assert!(session.session_allowed_tools.contains("approved"));

        session.apply_plan_action(&json!({"action": "on"})).unwrap();
        assert_eq!(session.permission_axes(), axes);
        assert!(outside_plan.is_cancelled());
        assert!(session.session_allowed_tools.is_empty());

        let in_plan = session.permission.approval_lifetime.clone();
        session
            .session_allowed_tools
            .insert("another approval".to_owned());
        session
            .apply_plan_action(&json!({"action": "on", "plan": "inspect"}))
            .unwrap();
        assert!(!in_plan.is_cancelled());
        assert!(session.session_allowed_tools.contains("another approval"));

        let changed = crate::runtime::permissions::PermissionAxes {
            approval: crate::runtime::permissions::ApprovalPolicy::Never,
            ..axes
        };
        session.set_permission_axes(changed).unwrap();
        assert!(in_plan.is_cancelled());
        assert!(session.session_allowed_tools.is_empty());

        session.set_permission_axes(axes).unwrap();
        assert!(session.session_allowed_tools.is_empty());
        assert!(!session.permission.approval_lifetime.is_cancelled());
    }

    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    async fn workspace_write_with_never_axes_denies_an_outside_write_without_a_prompt() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::AskForApproval);
        let mut session = AgentSession::new(config).unwrap();

        session
            .set_permission_axes(crate::runtime::permissions::PermissionAxes::new(
                SandboxMode::WorkspaceWrite,
                crate::runtime::permissions::ApprovalPolicy::Never,
            ))
            .unwrap();
        assert_eq!(session.permission_preset(), PermissionPreset::Custom);
        assert_eq!(
            session.approval_policy(),
            crate::runtime::permissions::ApprovalPolicy::Never
        );
        let call = crate::runtime::model::ToolCall {
            id: "call-write-outside".to_owned(),
            name: "write".to_owned(),
            input: json!({"path": "/tmp/outside.txt", "content": "x"}),
            arguments_error: None,
        };
        let mut allowed = std::collections::HashSet::new();
        let error = match crate::runtime::tools::authorize(
            &call,
            &session.tool_dir,
            &mut session.permission,
            None,
            &mut allowed,
            &CancellationToken::new(),
            None,
        )
        .await
        {
            Ok(_) => panic!("`never` must refuse an outside write instead of asking"),
            Err(error) => error,
        };
        assert!(error.to_string().contains("never"), "{error:?}");
    }

    #[tokio::test]
    async fn direct_rpc_bash_is_denied_in_plan_mode_without_a_sandbox() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::AskForApproval);
        let mut session = AgentSession::new(config).unwrap();
        session.apply_plan_action(&json!({"action": "on"})).unwrap();
        session.permission.sandbox_active = false;
        let handle = session.rpc_bash_execution_handle();
        let task = handle.start("true", false);
        let error = task
            .execute_and_record(&mut |_delta| Ok(()))
            .await
            .expect_err("plan mode must not run direct RPC bash");
        assert!(
            error.to_string().contains("not permitted"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test]
    async fn direct_rpc_bash_honors_standing_rules_and_rejects_retired_permission_handles() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        if cfg!(target_os = "macos") {
            config.permission_preset = Some(PermissionPreset::FullAccess);
            config.approval_policy =
                Some(crate::runtime::permissions::ApprovalPolicy::UnlessTrusted);
        } else {
            config.permission_preset = Some(PermissionPreset::AskForApproval);
        }
        let mut session = AgentSession::new(config).unwrap();
        session.set_tool_command_executor(Arc::new(LocalToolCommandExecutor::default()));
        session.permission.rules =
            PermissionRules::from_json(r#"{"allow":["Bash(echo allowed:*)"]}"#).unwrap();

        let handle = session.rpc_bash_execution_handle();
        let good = handle
            .start("echo allowed", false)
            .execute_and_record(&mut |_| Ok(()))
            .await
            .unwrap();
        assert_eq!(good.output.trim(), "allowed");
        let denied = handle
            .start("echo other", false)
            .execute_and_record(&mut |_| Ok(()))
            .await
            .expect_err("an unmatched command still needs approval");
        assert!(
            denied.to_string().contains("requires permission"),
            "{denied:#}"
        );

        session
            .set_permission_axes(PermissionPreset::ReadOnly.axes())
            .unwrap();
        let retired = handle
            .start("echo allowed", false)
            .execute_and_record(&mut |_| Ok(()))
            .await
            .expect_err("an old direct shell handle cannot reuse the previous boundary");
        assert!(
            retired.to_string().contains("permission settings changed"),
            "{retired:#}"
        );
    }

    #[test]
    fn in_memory_sessions_keep_a_stable_provider_routing_id() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();

        session.refresh_request_session_id();
        let first = session
            .request_options
            .session_id
            .clone()
            .expect("in-memory routing ID");
        assert!(!first.is_empty());
        session.refresh_request_session_id();
        assert_eq!(
            session.request_options.session_id.as_deref(),
            Some(first.as_str())
        );
        assert_eq!(
            session
                .subagent_config
                .request_options
                .session_id
                .as_deref(),
            Some(first.as_str())
        );
    }

    #[test]
    fn scoped_models_are_retained_on_the_session() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.scoped_models = vec![
            ScopedModel {
                provider: "anthropic".to_owned(),
                model_id: "claude-sonnet-4-5".to_owned(),
                thinking_level: Some(ThinkingSelection::Level(ThinkingLevel::High)),
            },
            ScopedModel {
                provider: "openai".to_owned(),
                model_id: "gpt-6.1-sol".to_owned(),
                thinking_level: None,
            },
        ];

        let expected = config.scoped_models.clone();
        let mut session = AgentSession::new(config).unwrap();
        assert_eq!(session.scoped_models(), expected.as_slice());

        let replacement = vec![ScopedModel {
            provider: "google".to_owned(),
            model_id: "gemini-3-pro".to_owned(),
            thinking_level: None,
        }];
        session.set_scoped_models(replacement.clone());
        assert_eq!(session.scoped_models(), replacement.as_slice());
    }

    #[test]
    fn legacy_runtime_defaults_use_pis_retry_and_compaction_values() {
        let defaults: SessionDefaults = serde_json::from_value(json!({
            "steeringMode": "one-at-a-time",
            "followUpMode": "one-at-a-time",
            "autoCompactionEnabled": false,
            "autoRetryEnabled": false
        }))
        .unwrap();

        assert_eq!(defaults.retry_max_retries, 3);
        assert_eq!(defaults.retry_base_delay_ms, 2_000);
        assert_eq!(defaults.retry_max_agent_delay_ms, 60_000);
        assert_eq!(defaults.compaction_reserve_tokens, 16_384);
        assert_eq!(defaults.compaction_keep_recent_tokens, 20_000);
    }

    #[test]
    fn fresh_memory_sessions_report_defaults_before_input() {
        let directory = tempfile::tempdir().unwrap();
        let defaults = SessionDefaults {
            steering_mode: QueueMode::All,
            follow_up_mode: QueueMode::OneAtATime,
            auto_compaction_enabled: false,
            auto_retry_enabled: false,
            codemode_mode: CodeModeMode::On,
            codemode_inline_budget: None,
            retry_max_retries: 7,
            retry_base_delay_ms: 250,
            retry_max_agent_delay_ms: 3_000,
            compaction_reserve_tokens: 1_234,
            compaction_keep_recent_tokens: 5_678,
        };
        let config = run_config(directory.path()).with_session_defaults(defaults);
        let mut session = AgentSession::new(config).unwrap();
        assert_runtime_settings(&session, defaults);

        session.queue_handle().set_follow_up_mode(QueueMode::All);
        session.set_auto_retry_enabled(true).unwrap();
        assert_eq!(session.new_session(None).unwrap(), None);
        assert_runtime_settings(
            &session,
            SessionDefaults {
                follow_up_mode: QueueMode::All,
                auto_retry_enabled: true,
                ..defaults
            },
        );
        assert!(
            session
                .session_read_handle()
                .unwrap()
                .load_flat()
                .unwrap()
                .entries
                .is_empty()
        );
    }

    #[tokio::test]
    async fn manual_compaction_aborts_and_waits_for_an_active_run() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        let queue = session.queue_handle();
        let run = queue
            .start(QueueRunState::Prompt, CancellationToken::new())
            .unwrap();
        let release = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            drop(run);
        });

        let mut events = Vec::new();
        let result = session
            .compact_with_events(None, &mut |event| {
                events.push(matches!(event, AgentEvent::CompactionStart { .. }));
                Ok(())
            })
            .await;

        let error = result.expect_err("empty session has nothing to compact");
        assert!(
            error.to_string().contains("Nothing to compact"),
            "{error:#}"
        );
        assert!(
            !error.to_string().contains("already processing"),
            "{error:#}"
        );
        assert_eq!(events, [true, false]);
        release.await.unwrap();
        assert!(!queue.status().running);
    }

    #[tokio::test]
    async fn reserved_session_defaults_restore_including_at_earlier_fork_points() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let defaults = SessionDefaults {
            steering_mode: QueueMode::OneAtATime,
            follow_up_mode: QueueMode::All,
            auto_compaction_enabled: false,
            auto_retry_enabled: false,
            codemode_mode: CodeModeMode::On,
            codemode_inline_budget: None,
            retry_max_retries: 9,
            retry_base_delay_ms: 300,
            retry_max_agent_delay_ms: 2_500,
            compaction_reserve_tokens: 2_222,
            compaction_keep_recent_tokens: 4_444,
        };
        let id = SessionId::new();
        let mut session = AgentSession::create_with_id(
            config.clone().with_session_defaults(defaults),
            store.clone(),
            id,
        )
        .unwrap();
        session.persist_pending_for_test().unwrap();
        assert_runtime_settings(&session, defaults);
        let source = store.load(id).unwrap();
        assert_eq!(source.metadata.0["runtimeDefaults"], json!(defaults));
        assert!(source.entries.is_empty());

        let first = store
            .append(
                id,
                "message",
                json!({"type": "user", "payload": "Fork here"}),
            )
            .unwrap();
        session.set_auto_retry_enabled(true).unwrap();
        session.queue_handle().set_steering_mode(QueueMode::All);
        drop(session);

        let mut resumed = AgentSession::resume(config.clone(), store.clone(), id).unwrap();
        assert_runtime_settings(
            &resumed,
            SessionDefaults {
                auto_retry_enabled: true,
                ..defaults
            },
        );
        resumed.queue_handle().set_steering_mode(QueueMode::All);
        let fork = resumed
            .fork_session(Some(first.id), SessionForkPosition::At)
            .await
            .unwrap();
        assert_runtime_settings(&resumed, defaults);
        assert_eq!(
            store.load(fork.session_id).unwrap().metadata.0["runtimeDefaults"],
            json!(defaults)
        );

        resumed.queue_handle().set_steering_mode(QueueMode::All);
        let next_id = resumed
            .new_session(Some(&fork.session_id.to_string()))
            .unwrap()
            .unwrap();
        resumed.persist_pending_for_test().unwrap();
        let next = AgentSession::resume(config, store, next_id).unwrap();
        assert_runtime_settings(
            &next,
            SessionDefaults {
                steering_mode: QueueMode::All,
                ..defaults
            },
        );
    }

    #[test]
    fn older_sessions_use_the_built_in_defaults_and_recorded_toggles() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let older = store.create(SessionMetadata::empty()).unwrap();
        let session = AgentSession::resume(config.clone(), store.clone(), older.id).unwrap();
        assert_runtime_settings(&session, SessionDefaults::default());

        store
            .append(
                older.id,
                "agent_settings_change",
                json!({"autoCompactionEnabled": true, "autoRetryEnabled": false}),
            )
            .unwrap();
        let resumed = AgentSession::resume(config, store, older.id).unwrap();
        assert_runtime_settings(
            &resumed,
            SessionDefaults {
                auto_retry_enabled: false,
                ..SessionDefaults::default()
            },
        );
    }

    #[test]
    fn resume_ignores_unknown_entry_kinds_but_keeps_messages_and_settings() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let session = AgentSession::create(config.clone(), store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let id = session.session_id().unwrap();
        store
            .append(id, "message", json!({"type": "user", "payload": "hello"}))
            .unwrap();
        store
            .append(
                id,
                "agent_settings_change",
                json!({"autoCompactionEnabled": false, "autoRetryEnabled": false}),
            )
            .unwrap();
        store
            .append(id, "future_entry_kind", json!({"version": 2}))
            .unwrap();
        drop(session);

        let resumed = AgentSession::resume(config, store, id).unwrap();
        assert_eq!(resumed.messages.len(), 1);
        assert!(!resumed.auto_compaction_enabled);
        assert!(!resumed.auto_retry_enabled);
        let projected = resumed
            .session_read_handle()
            .expect("persisted session exposes a read handle")
            .load_flat()
            .unwrap();
        assert_eq!(projected.message_count, 1);
        assert_eq!(projected.messages.len(), 1);
        assert!(!projected.auto_compaction_enabled);
        assert!(!projected.auto_retry_enabled);
    }

    #[tokio::test]
    async fn resume_uses_the_recorded_working_directory_unless_overridden() {
        let parent = tempfile::tempdir().unwrap();
        let project = parent.path().join("project-a");
        let elsewhere = parent.path().join("project-b");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::create_dir_all(&elsewhere).unwrap();
        let project = project.canonicalize().unwrap();
        let elsewhere = elsewhere.canonicalize().unwrap();
        let store = SessionStore::project(&project);
        let created = AgentSession::create(run_config(&project), store.clone()).unwrap();
        created.persist_pending_for_test().unwrap();
        let id = created.session_id().unwrap();
        assert_eq!(vanora_core_session_cwd(&store, id), Some(project.clone()));
        drop(created);

        let mut resumed = AgentSession::resume(run_config(&elsewhere), store.clone(), id).unwrap();
        assert_eq!(resumed.tool_dir, project);
        let mut output = String::new();
        let result = resumed
            .execute_bash_rpc(
                print_working_directory_command(),
                true,
                &mut |delta| {
                    output.push_str(delta);
                    Ok(())
                },
                &mut |_| Ok(()),
            )
            .await
            .unwrap();
        assert_eq!(
            printed_directory(&result.output),
            project,
            "bash must start in the session working directory"
        );
        assert_eq!(printed_directory(&output), project);

        let explicit =
            AgentSession::resume_with_tool_dir(run_config(&elsewhere), store, id).unwrap();
        assert_eq!(explicit.tool_dir, elsewhere);
    }

    /// A command that prints the shell's working directory as a native path.
    fn print_working_directory_command() -> &'static str {
        #[cfg(windows)]
        {
            match crate::runtime::tool_shell::tool_shell().kind() {
                crate::runtime::tool_shell::ToolShellKind::WindowsPowerShell => {
                    "(Get-Location).Path"
                }
                // Git Bash's `pwd` prints `/c/...`; `-W` prints `C:/...`.
                _ => "pwd -W",
            }
        }
        #[cfg(not(windows))]
        {
            "pwd"
        }
    }

    /// The directory a shell printed. Windows spells one directory several
    /// ways (`C:/x`, `C:\x`, `\\?\C:\x`), so there it is canonicalized.
    fn printed_directory(output: &str) -> PathBuf {
        let path = PathBuf::from(output.trim());
        if cfg!(windows) {
            path.canonicalize().unwrap_or(path)
        } else {
            path
        }
    }

    fn vanora_core_session_cwd(store: &SessionStore, id: SessionId) -> Option<PathBuf> {
        store
            .load(id)
            .ok()
            .and_then(|snapshot| session_working_directory(&snapshot))
    }

    #[tokio::test]
    async fn reserved_create_and_fork_save_thinking_before_resume() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-5.4".to_owned();
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Low);

        let id = SessionId::new();
        let session = AgentSession::create_with_id(config.clone(), store.clone(), id).unwrap();
        session.persist_pending_for_test().unwrap();
        assert_eq!(session.session_id(), Some(id));
        let source = store.load(id).unwrap();
        let [initial] = source.entries.as_slice() else {
            panic!("expected one initial thinking selection");
        };
        assert_eq!(source.active_leaf, Some(initial.id));
        assert_eq!(initial.kind, "thinking_level_change");
        assert_eq!(initial.data, json!({"thinkingLevel": "low"}));

        let (_, extra_entry) = prepare_session_fork(&config, &source, source.active_leaf)
            .await
            .unwrap();
        assert!(extra_entry.is_none());

        config.thinking_selection = ThinkingSelection::Off;
        let (fork_config, extra_entry) = prepare_session_fork(&config, &source, source.active_leaf)
            .await
            .unwrap();
        let target = SessionId::new();
        let fork = store
            .create_branch_with_id(id, source.active_leaf, target, extra_entry)
            .unwrap();
        let [copied, changed] = fork.entries.as_slice() else {
            panic!("expected the copied selection and override");
        };
        assert_eq!(fork.active_leaf, Some(changed.id));
        assert_eq!(changed.parent_id, Some(copied.id));
        assert_eq!(changed.kind, "thinking_level_change");
        assert_eq!(changed.data, json!({"thinkingLevel": "off"}));

        let resumed = AgentSession::resume(fork_config, store.clone(), target).unwrap();
        assert_eq!(resumed.thinking_selection(), ThinkingSelection::Off);
        assert_eq!(store.load(target).unwrap(), fork);
        assert_eq!(store.load(id).unwrap(), source);
    }

    #[test]
    fn persistent_session_stats_read_the_store_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let session = AgentSession::create(config.clone(), store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let id = session.session_id().unwrap();
        assert_eq!(session.session_stats().total_messages, 0);

        store
            .append(
                id,
                "message",
                json!({"type": "user", "payload": "stored prompt"}),
            )
            .unwrap();
        let stats = session.session_stats();
        assert_eq!(stats.user_messages, 1);
        assert_eq!(stats.total_messages, 1);

        let resumed = AgentSession::resume(config, store, id).unwrap();
        let resumed_stats = resumed.session_stats();
        assert_eq!(resumed_stats.user_messages, 1);
        assert_eq!(resumed_stats.total_messages, 1);
    }

    #[test]
    fn persistent_append_keeps_the_read_snapshot_in_sync() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let read_snapshot = Arc::new(Mutex::new(session.clone()));
        let persistence = Persistence::existing(store.clone(), session.id);

        for text in ["first", "second", "third"] {
            let entry = persistence
                .append(&read_snapshot, "message", json!(text), false)
                .unwrap();
            let local = read_snapshot.lock().unwrap().clone();
            assert_eq!(local.entries.last(), Some(&entry));
            assert_eq!(local.active_leaf, Some(entry.id));
            assert_eq!(local, store.load(session.id).unwrap());
        }

        // An append this persistence handle did not see leaves the in-memory
        // copy behind, forcing the next append to reload the stored session.
        store
            .append(session.id, "message", json!("elsewhere"))
            .unwrap();
        assert_eq!(read_snapshot.lock().unwrap().entries.len(), 3);
        assert_eq!(store.load(session.id).unwrap().entries.len(), 4);
        let entry = persistence
            .append(&read_snapshot, "message", json!("after elsewhere"), false)
            .unwrap();
        let local = read_snapshot.lock().unwrap().clone();
        assert_eq!(local.entries.last(), Some(&entry));
        assert_eq!(local, store.load(session.id).unwrap());
        assert_eq!(local.entries.len(), 5);
    }

    #[test]
    fn snapshot_reuses_the_in_memory_copy_until_the_store_changes() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let session = store.create(SessionMetadata::empty()).unwrap();
        let read_snapshot = Arc::new(Mutex::new(session.clone()));
        let persistence = Persistence::existing(store.clone(), session.id);

        let first = persistence
            .append(&read_snapshot, "message", json!("first"), false)
            .unwrap();
        let cached = persistence.snapshot(&read_snapshot).unwrap();
        assert_eq!(persistence.load_count(), 0);
        assert_eq!(cached.entries.last(), Some(&first));
        assert_eq!(cached, read_snapshot.lock().unwrap().clone());

        // The in-memory leaf no longer describes the file this handle wrote.
        read_snapshot.lock().unwrap().active_leaf = None;
        let reloaded = persistence.snapshot(&read_snapshot).unwrap();
        assert_eq!(persistence.load_count(), 1);
        assert_eq!(reloaded.active_leaf, Some(first.id));

        // An append from another handle changes the file the remembered state
        // proved, so the next read must load the new entry.
        let elsewhere = store
            .append(session.id, "message", json!("elsewhere"))
            .unwrap();
        let reloaded = persistence.snapshot(&read_snapshot).unwrap();
        assert_eq!(persistence.load_count(), 2);
        assert_eq!(reloaded.entries.last(), Some(&elsewhere));
    }

    #[test]
    fn compaction_checkpoints_and_rpc_bash_are_classified_separately() {
        let checkpoint_response_id = json!({
            "version": 1,
            "summary": "Earlier work",
            "tokensBefore": 50_000,
            "retainedMessages": 0,
            "usage": {"input_tokens": 100, "output_tokens": 20}
        })
        .to_string();
        let entries = vec![
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "user_at",
                    "payload": {"text": "hello", "timestamp": 1}
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {
                        "text": "response",
                        "tool_calls": [],
                        "usage": {"input_tokens": 10, "output_tokens": 5}
                    }
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "tool_result",
                    "payload": {
                        "id": "call",
                        "content": "result",
                        "is_error": false,
                        "replay": {"usage": {"cacheRead": 3}}
                    }
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {
                        "text": "",
                        "tool_calls": [],
                        "stop_reason": crate::runtime::model::COMPACTION_CHECKPOINT_STOP_REASON,
                        "response_id": checkpoint_response_id
                    }
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "user",
                    "payload": "Ran `pwd`\n```\n/tmp\n```",
                    "vanoraRpcBash": true
                }),
            },
        ];
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            entries,
            active_leaf: None,
        };

        let stats = compute_session_stats(&snapshot, None);

        assert_eq!(stats.user_messages, 1);
        assert_eq!(stats.assistant_messages, 1);
        assert_eq!(stats.tool_results, 1);
        assert_eq!(stats.total_messages, 4);
        assert_eq!(stats.tokens.input, 110);
        assert_eq!(stats.tokens.output, 25);
        assert_eq!(stats.tokens.cache_read, 3);
        assert_eq!(stats.tokens.total, 138);
    }

    #[test]
    fn compaction_entry_usage_is_counted_once() {
        let entries = vec![
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "user_at",
                    "payload": {"text": "hello", "timestamp": 1}
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: COMPACTION_ENTRY_KIND.to_owned(),
                data: json!({
                    "summary": "Earlier work",
                    "tokensBefore": 50_000,
                    "details": {
                        "kind": crate::runtime::model::COMPACTION_CHECKPOINT_STOP_REASON,
                        "checkpoint": {
                            "version": 1,
                            "summary": "Earlier work",
                            "tokensBefore": 50_000,
                            "retainedMessages": 0,
                            "usage": {"input_tokens": 999, "output_tokens": 999}
                        }
                    },
                    "fromHook": false,
                    "usage": {"input_tokens": 100, "output_tokens": 20}
                }),
            },
        ];
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            entries,
            active_leaf: None,
        };

        let stats = compute_session_stats(&snapshot, None);

        assert_eq!(stats.total_messages, 1);
        assert_eq!(stats.tokens.input, 100);
        assert_eq!(stats.tokens.output, 20);
        assert_eq!(stats.tokens.total, 120);
    }

    #[test]
    fn saved_responses_give_the_last_cache_rate_and_the_writing_speed() {
        let assistant = |usage: serde_json::Value, replay: serde_json::Value| SessionEntry {
            id: EntryId::new(),
            parent_id: None,
            created_at_ms: 0,
            kind: "message".to_owned(),
            data: json!({
                "type": "assistant",
                "payload": {"text": "", "tool_calls": [], "usage": usage, "replay": replay}
            }),
        };
        let entries = vec![
            // Saved before the first token's time was kept: its whole duration counts.
            assistant(
                json!({"input_tokens": 100, "output_tokens": 300, "cache_read_tokens": 100}),
                json!({"durationMs": 10_000}),
            ),
            // 400 tokens written in the 4 s after its first token.
            assistant(
                json!({"input_tokens": 200, "output_tokens": 400, "cache_read_tokens": 800}),
                json!({"durationMs": 5_000, "firstTokenMs": 1_000}),
            ),
            // A failed request reported no usage: the rate and speed above stand.
            assistant(json!(null), json!({"durationMs": 300})),
        ];
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            entries,
            active_leaf: None,
        };

        let stats = compute_session_stats(&snapshot, None);

        assert_eq!(stats.last_cache_hit_rate, Some(80.0));
        assert_eq!(stats.token_speed.last, Some(100.0));
        assert_eq!(stats.token_speed.responses, 2);
        assert_eq!(stats.token_speed.tokens, 700);
        assert!((stats.token_speed.seconds - 14.0).abs() < 1e-9);
    }

    #[test]
    fn session_cost_groups_every_usage_kind_under_the_header_model() {
        let entries = vec![
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {
                        "text": "response",
                        "tool_calls": [],
                        "usage": {"input_tokens": 10, "cost": {"total": 0.5}}
                    }
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "tool_result",
                    "payload": {
                        "id": "call",
                        "content": "result",
                        "is_error": false,
                        "replay": {"usage": {"cacheRead": 3, "cost": {"total": 0.25}}}
                    }
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: COMPACTION_ENTRY_KIND.to_owned(),
                data: json!({
                    "summary": "Earlier work",
                    "tokensBefore": 100,
                    "fromHook": false,
                    "usage": {"input_tokens": 4, "cost": {"total": 0.25}}
                }),
            },
        ];
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::new(json!({"provider": "anthropic", "model": "claude-x"})),
            entries,
            active_leaf: None,
        };

        let stats = compute_session_stats(&snapshot, None);

        assert_eq!(stats.cost, 1.0);
        assert_eq!(stats.cost_by_model.len(), 1);
        assert_eq!(
            stats.cost_by_model.get("anthropic/claude-x").copied(),
            Some(1.0)
        );
        assert_eq!(stats.cache_rebilled, 0.0);
    }

    #[test]
    fn session_cost_follows_model_changes_on_each_branch() {
        let first = EntryId::new();
        let switch = EntryId::new();
        let entries = vec![
            SessionEntry {
                id: first,
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {
                        "text": "first",
                        "tool_calls": [],
                        "usage": {"input_tokens": 10, "cost": {"total": 0.5}}
                    }
                }),
            },
            SessionEntry {
                id: switch,
                parent_id: Some(first),
                created_at_ms: 0,
                kind: "model_change".to_owned(),
                data: json!({"provider": "openai", "modelId": "gpt-5"}),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: Some(switch),
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {
                        "text": "second",
                        "tool_calls": [],
                        "usage": {"input_tokens": 20, "cost": {"total": 1.5}}
                    }
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: Some(first),
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {"usage": {"input_tokens": 3, "cost": {"total": 1.0}}}
                }),
            },
            SessionEntry {
                id: EntryId::new(),
                parent_id: Some(first),
                created_at_ms: 0,
                kind: crate::runtime::session_read::MODEL_USAGE_ENTRY_KIND.to_owned(),
                data: json!({
                    "provider": "openai",
                    "modelId": "gpt-5",
                    "reason": "automatic_review",
                    "usage": {"input_tokens": 2, "cost": {"total": 0.25}}
                }),
            },
        ];
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::new(json!({"provider": "anthropic", "model": "claude-x"})),
            entries,
            active_leaf: None,
        };

        let stats = compute_session_stats(&snapshot, None);

        assert_eq!(stats.cost, 3.25);
        assert_eq!(
            stats.cost_by_model.get("anthropic/claude-x").copied(),
            Some(1.5)
        );
        assert_eq!(stats.cost_by_model.get("openai/gpt-5").copied(), Some(1.75));
        assert_eq!(stats.tokens.input, 35);
        assert_eq!(stats.total_messages, 3);
        assert_eq!(stats.cost_by_model.len(), 2);
    }

    #[test]
    fn session_cost_uses_unknown_without_a_model_label() {
        let entries = vec![
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {
                        "text": "response",
                        "tool_calls": [],
                        "usage": {"input_tokens": 10, "cost": {"total": 0.4}}
                    }
                }),
            },
            // Usage without a reported cost must not create a bucket.
            SessionEntry {
                id: EntryId::new(),
                parent_id: None,
                created_at_ms: 0,
                kind: "message".to_owned(),
                data: json!({
                    "type": "assistant",
                    "payload": {
                        "text": "free",
                        "tool_calls": [],
                        "usage": {"input_tokens": 5}
                    }
                }),
            },
        ];
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            entries,
            active_leaf: None,
        };

        let stats = compute_session_stats(&snapshot, None);

        assert_eq!(stats.cost, 0.4);
        assert_eq!(stats.cost_by_model.len(), 1);
        assert_eq!(stats.cost_by_model.get("unknown").copied(), Some(0.4));
    }

    #[test]
    fn user_at_entries_are_fork_messages() {
        let id = EntryId::new();
        let entries = [SessionEntry {
            id,
            parent_id: None,
            created_at_ms: 0,
            kind: "message".to_owned(),
            data: json!({
                "type": "user_at",
                "payload": {"text": "fork this", "timestamp": 7}
            }),
        }];

        let messages = session_fork_messages(entries.iter());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["entryId"], id.to_string());
        assert_eq!(messages[0]["text"], "fork this");
    }

    #[tokio::test]
    async fn set_model_clamps_thinking_and_persists_the_effective_level() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-5.4".to_owned();
        config.api_key_override = Some("test-key".to_owned());
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        assert_eq!(
            session.thinking_selection(),
            ThinkingSelection::Level(ThinkingLevel::High)
        );

        let model = session.set_model("openai", "gpt-4o-mini").await.unwrap();

        assert_eq!(model["id"], "gpt-4o-mini");
        assert_eq!(session.thinking_selection(), ThinkingSelection::Off);
        assert_eq!(session.request_options.reasoning, None);
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        let thinking = snapshot
            .active_branch()
            .unwrap()
            .into_iter()
            .rev()
            .find(|entry| entry.kind == "thinking_level_change")
            .unwrap();
        assert_eq!(thinking.data, json!({"thinkingLevel": "off"}));
    }

    #[tokio::test]
    async fn reselecting_the_active_model_uses_the_new_credential() -> Result<()> {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};

        let directory = tempfile::tempdir()?;
        let transport = MockTransport::with_handler(|_| {
            MockResponse::new(
                200,
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
            )
        });
        let mut config = run_config(directory.path());
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::new(config)?;

        for (index, key) in ["sk-reselected", "sk-queued"].into_iter().enumerate() {
            session
                .runtime_provider_overrides
                .get_mut("openai")
                .unwrap()
                .api_key = Some(key.to_owned());
            if index == 0 {
                session.set_model("openai", "gpt-4o-mini").await?;
            } else {
                let pending = session.pending_switch_handle();
                pending.request_model("openai", "gpt-4o-mini")?;
                apply_pending(&mut session, &pending).await;
            }
            session
                .provider
                .complete(
                    &[],
                    "system",
                    &[],
                    &session.request_options,
                    &mut |_| Ok(()),
                )
                .await?;
            assert_eq!(
                transport.request(index).headers["authorization"],
                format!("Bearer {key}")
            );
        }
        Ok(())
    }

    #[test]
    fn pending_fast_switch_validates_the_provider_and_keeps_the_chosen_speed() {
        let pending = PendingSwitchHandle::default();
        assert!(
            pending
                .request_model_with_speed("openai", "gpt-4o-mini", ModelSpeed::Fast)
                .is_err()
        );
        assert!(!pending.has_pending());
        assert_eq!(
            pending
                .request_model_with_speed("openai-codex", "gpt-6.2-sol", ModelSpeed::Fast)
                .unwrap()["modelSpeed"],
            "fast"
        );
        assert_eq!(pending.take().model.unwrap().speed, ModelSpeed::Fast);
        assert_eq!(
            pending
                .request_model("openai-codex", "gpt-6.2-sol")
                .unwrap()["modelSpeed"],
            "standard"
        );
        assert_eq!(pending.take().model.unwrap().speed, ModelSpeed::Standard);
    }

    #[test]
    fn pending_switch_keeps_an_idle_session_from_being_reopened() {
        let directory = tempfile::tempdir().unwrap();
        let session = AgentSession::new(run_config(directory.path())).unwrap();
        assert!(!session.has_nonpersistent_runtime_state());

        let pending = session.pending_switch_handle();
        pending.request_thinking(ThinkingSelection::Off);
        assert!(session.has_nonpersistent_runtime_state());

        pending.take();
        assert!(!session.has_nonpersistent_runtime_state());
    }

    #[test]
    fn joined_team_keeps_idle_session_from_reclamation_and_new_session_releases_tasks() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut session = AgentSession::create(run_config(directory.path()), store).unwrap();
        assert!(!session.has_nonpersistent_runtime_state());

        session.join_team(Some("standby-crew")).unwrap();
        assert!(session.has_nonpersistent_runtime_state());

        let session_id = session.session_id().unwrap().to_string();
        let (_, root) = session.subagent_config.team.current(&session_id).unwrap();
        let task =
            crate::runtime::team::create_task(&root, &session_id, "standby task", "", &[]).unwrap();
        crate::runtime::team::claim_task(&root, &task.id, &session_id).unwrap();

        // Switching via `/new` leaves the team and releases the member's in_progress task.
        session.new_session(None).unwrap();
        assert!(!session.has_nonpersistent_runtime_state());
        let tasks = crate::runtime::team::list_tasks(&root).unwrap();
        assert_eq!(tasks[0].status, "pending");
        assert_eq!(tasks[0].owner, None);
    }

    #[tokio::test]
    async fn pending_model_switch_clamps_and_persists_the_effective_thinking_level() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-5.4".to_owned();
        config.api_key_override = Some("test-key".to_owned());
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let pending = session.pending_switch_handle();
        pending.request_model("openai", "gpt-4o-mini").unwrap();
        pending.request_thinking(ThinkingSelection::Level(ThinkingLevel::High));

        apply_pending_switches(
            &mut session.provider,
            &mut session.subagent_config,
            &mut session.request_options,
            &mut session.thinking_selection,
            &mut session.configured_reasoning,
            &mut session.credential_type,
            &session.runtime_provider_overrides,
            session.persistence.as_ref(),
            &session.read_snapshot,
            &session.scoped_models,
            &mut session.auto_compaction_enabled,
            &mut session.auto_retry_enabled,
            &pending,
            &mut |_| Ok(()),
        )
        .await
        .unwrap();

        assert_eq!(session.model_info().unwrap()["id"], "gpt-4o-mini");
        assert_eq!(session.thinking_selection(), ThinkingSelection::Off);
        assert!(!pending.has_pending());
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        let thinking = snapshot
            .active_branch()
            .unwrap()
            .into_iter()
            .rev()
            .find(|entry| entry.kind == "thinking_level_change")
            .unwrap();
        assert_eq!(thinking.data, json!({"thinkingLevel": "off"}));
    }

    #[tokio::test]
    async fn pending_model_cycle_respects_scope_and_wraps_both_directions() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-4o-mini".to_owned();
        config.api_key_override = Some("test-key".to_owned());
        config.scoped_models = vec![
            ScopedModel {
                provider: "openai".to_owned(),
                model_id: "gpt-4o-mini".to_owned(),
                thinking_level: None,
            },
            ScopedModel {
                provider: "openai".to_owned(),
                model_id: "gpt-5.4".to_owned(),
                thinking_level: None,
            },
        ];
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let pending = session.pending_switch_handle();

        pending.request_model_cycle(ModelCycleDirection::Backward);
        apply_pending(&mut session, &pending).await;
        assert_eq!(session.model_info().unwrap()["id"], "gpt-5.4");
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        assert_eq!(
            last_entry(&snapshot, "model_change"),
            json!({"provider": "openai", "modelId": "gpt-5.4"})
        );

        pending.request_model_cycle(ModelCycleDirection::Forward);
        apply_pending(&mut session, &pending).await;
        assert_eq!(session.model_info().unwrap()["id"], "gpt-4o-mini");
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        assert_eq!(
            last_entry(&snapshot, "model_change"),
            json!({"provider": "openai", "modelId": "gpt-4o-mini"})
        );
        assert!(!pending.has_pending());
    }

    #[tokio::test]
    async fn pending_thinking_cycle_wraps_and_persists_the_effective_level() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-6.1-sol".to_owned();
        config.api_key_override = Some("test-key".to_owned());
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Max);
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let pending = session.pending_switch_handle();

        pending.request_thinking_cycle();
        apply_pending(&mut session, &pending).await;

        assert_eq!(
            session.thinking_selection(),
            ThinkingSelection::Level(ThinkingLevel::Low)
        );
        assert_eq!(session.request_options.reasoning, Some(ThinkingLevel::Low));
        assert!(!pending.has_pending());
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        assert_eq!(
            last_entry(&snapshot, "thinking_level_change"),
            json!({"thinkingLevel": "low"})
        );
    }

    #[tokio::test]
    async fn pending_cycles_apply_in_order_before_auto_toggles() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-6.1-sol".to_owned();
        config.api_key_override = Some("test-key".to_owned());
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Max);
        config.scoped_models = vec![
            ScopedModel {
                provider: "openai".to_owned(),
                model_id: "gpt-6.1-sol".to_owned(),
                thinking_level: None,
            },
            ScopedModel {
                provider: "openai".to_owned(),
                model_id: "gpt-6-astra".to_owned(),
                thinking_level: None,
            },
        ];
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let pending = session.pending_switch_handle();

        pending.request_model_cycle(ModelCycleDirection::Forward);
        pending.request_thinking_cycle();
        pending.request_auto_compaction(false);
        pending.request_auto_retry(false);
        apply_pending(&mut session, &pending).await;

        assert_eq!(session.model_info().unwrap()["id"], "gpt-6-astra");
        assert_eq!(
            session.thinking_selection(),
            ThinkingSelection::Level(ThinkingLevel::Low)
        );
        assert!(!session.auto_compaction_enabled());
        assert!(!session.auto_retry_enabled());
        let snapshot = store.load(session.session_id().unwrap()).unwrap();
        let kinds: Vec<_> = snapshot
            .active_branch()
            .unwrap()
            .into_iter()
            .map(|entry| entry.kind.as_str())
            .collect();
        let tail = &kinds[kinds.len().saturating_sub(3)..];
        assert_eq!(
            tail,
            [
                "model_change",
                "thinking_level_change",
                "agent_settings_change"
            ]
        );
        assert_eq!(
            last_entry(&snapshot, "agent_settings_change"),
            json!({"autoCompactionEnabled": false, "autoRetryEnabled": false})
        );
        let settings = persisted_session_settings(&snapshot).unwrap();
        assert!(!settings.auto_compaction_enabled);
        assert!(!settings.auto_retry_enabled);
        assert!(!pending.has_pending());
    }

    #[test]
    fn new_and_resume_clamp_explicit_thinking_to_the_model_levels() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-4o-mini".to_owned();
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);

        let memory = AgentSession::new(config.clone()).unwrap();
        assert_eq!(memory.thinking_selection(), ThinkingSelection::Off);

        let id = SessionId::new();
        let created = AgentSession::create_with_id(config.clone(), store.clone(), id).unwrap();
        created.persist_pending_for_test().unwrap();
        assert_eq!(created.thinking_selection(), ThinkingSelection::Off);
        drop(created);

        let resumed = AgentSession::resume(config, store, id).unwrap();
        assert_eq!(resumed.thinking_selection(), ThinkingSelection::Off);
    }

    #[tokio::test]
    async fn in_place_fork_restores_branch_model_and_clears_transient_state() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-5.4".to_owned();
        config.api_key_override = Some("test-key".to_owned());
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let id = session.session_id().unwrap();
        let fork_point = store
            .append(
                id,
                "message",
                json!({"type": "user", "payload": "branch from here"}),
            )
            .unwrap();
        session.set_model("openai", "gpt-4o-mini").await.unwrap();
        assert_eq!(session.thinking_selection(), ThinkingSelection::Off);
        session.queue_handle().steer("queued steering");
        session.queue_handle().follow_up("queued follow-up");
        session
            .pending_switch_handle()
            .request_model("openai", "gpt-4o-mini")
            .unwrap();
        session
            .pending_switch_handle()
            .request_thinking(ThinkingSelection::Level(ThinkingLevel::High));
        session.mid_convo_state = crate::runtime::agent::MidConvoState {
            system_prompt: Some("previous prompt".to_owned()),
            tools: Vec::new(),
        };

        let result = session
            .fork_session(Some(fork_point.id), SessionForkPosition::At)
            .await
            .unwrap();

        assert_eq!(result.session_id, session.session_id().unwrap());
        assert_eq!(session.model_info().unwrap()["id"], "gpt-5.4");
        assert_eq!(
            session.thinking_selection(),
            ThinkingSelection::Level(ThinkingLevel::High)
        );
        let queue = session.queue_handle().snapshot();
        assert!(queue.steering.is_empty());
        assert!(queue.follow_up.is_empty());
        assert!(!session.pending_switch_handle().has_pending());
        assert!(session.mid_convo_state.system_prompt.is_none());
        assert!(session.mid_convo_state.tools.is_empty());
    }

    #[tokio::test]
    async fn fork_before_accepts_user_at_entries() {
        let directory = tempfile::tempdir().unwrap();
        let root = directory.path().canonicalize().unwrap();
        let store = SessionStore::project(&root);
        let config = run_config(&root);
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let id = session.session_id().unwrap();
        let entry = store
            .append(
                id,
                "message",
                json!({
                    "type": "user_at",
                    "payload": {"text": "fork from user_at", "timestamp": 1}
                }),
            )
            .unwrap();

        let result = session
            .fork_session(Some(entry.id), SessionForkPosition::Before)
            .await
            .unwrap();

        assert_eq!(result.selected_text.as_deref(), Some("fork from user_at"));
        assert!(result.selected_images.is_empty());
        let reader = session.session_read_handle().unwrap();
        assert!(reader.session_file().is_none());
        session.set_session_name("Draft branch").unwrap();
        assert!(!store.session_path(result.session_id).exists());

        append_conversation_message(
            session.persistence.as_ref(),
            &session.read_snapshot,
            &model::Message::User("First message on the branch".to_owned()),
            &[],
        )
        .unwrap();
        let saved = store.load(result.session_id).unwrap();
        assert_eq!(saved.display_name(), Some("Draft branch"));
        assert_eq!(
            saved.first_message_preview().as_deref(),
            Some("First message on the branch")
        );
        assert_eq!(
            reader.session_file().as_deref(),
            Some(store.session_path(result.session_id).as_path())
        );
    }

    #[test]
    fn labels_persist_resume_and_appear_in_read_snapshots() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let mut session = AgentSession::create(config.clone(), store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let id = session.session_id().unwrap();
        let message = store
            .append(id, "message", json!({"type": "user", "payload": "hello"}))
            .unwrap();

        session
            .set_entry_label(message.id, Some("checkpoint".to_owned()))
            .unwrap();

        let stored = store.load(id).unwrap();
        let label_entry = stored.active_branch().unwrap().pop().unwrap();
        assert_eq!(label_entry.kind, "label");
        assert_eq!(label_entry.data["targetId"], json!(message.id.to_string()));
        assert_eq!(label_entry.data["label"], json!("checkpoint"));

        let view = session.session_read_handle().unwrap().load_flat().unwrap();
        let label = &view.labels[&message.id.to_string()];
        assert_eq!(label.label, "checkpoint");
        assert_eq!(label.timestamp_ms, label_entry.created_at_ms);
        assert_eq!(view.fork_messages.len(), 1);
        assert_eq!(view.stats.total_messages, 1);
        let tree = view
            .nested_tree(SessionTreeOrder::Append, 64, Value::clone)
            .unwrap();
        let node = tree
            .iter()
            .find(|node| node["entry"]["id"] == json!(message.id.to_string()))
            .unwrap();
        assert_eq!(node["label"], json!("checkpoint"));
        assert_eq!(
            node["labelTimestamp"],
            json!(pi_iso_timestamp(label_entry.created_at_ms).unwrap())
        );

        let mut resumed = AgentSession::resume(config, store.clone(), id).unwrap();
        let resumed_view = resumed.session_read_handle().unwrap().load_flat().unwrap();
        assert_eq!(
            resumed_view.labels[&message.id.to_string()].label,
            "checkpoint"
        );

        resumed.set_entry_label(message.id, None).unwrap();
        assert!(store.load(id).unwrap().labels().is_empty());
    }

    #[tokio::test]
    async fn fork_restores_only_labels_for_entries_on_the_branch() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let id = session.session_id().unwrap();
        let first = store
            .append(id, "message", json!({"type": "user", "payload": "first"}))
            .unwrap();
        session
            .set_entry_label(first.id, Some("first label".to_owned()))
            .unwrap();
        let second = store
            .append(id, "message", json!({"type": "user", "payload": "second"}))
            .unwrap();
        session
            .set_entry_label(second.id, Some("second label".to_owned()))
            .unwrap();
        let third = store
            .append(id, "message", json!({"type": "user", "payload": "third"}))
            .unwrap();
        session
            .set_entry_label(third.id, Some("off branch".to_owned()))
            .unwrap();

        let fork = session
            .fork_session(Some(second.id), SessionForkPosition::At)
            .await
            .unwrap();
        let branch = store.load(fork.session_id).unwrap();
        let labels = branch.labels();
        assert_eq!(labels.len(), 2);
        assert!(!labels.values().any(|label| label.label == "off branch"));
        let branch_first = branch
            .entries
            .iter()
            .find(|entry| entry.data["payload"] == json!("first"))
            .unwrap();
        let branch_second = branch
            .entries
            .iter()
            .find(|entry| entry.data["payload"] == json!("second"))
            .unwrap();
        assert_eq!(labels[&branch_first.id].label, "first label");
        assert_eq!(labels[&branch_second.id].label, "second label");
        assert_ne!(branch_first.id, first.id);
        assert_eq!(branch.entries.last().unwrap().kind, "label");
    }

    #[test]
    fn labels_require_a_target_on_the_active_branch() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let mut session = AgentSession::create(config, store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let id = session.session_id().unwrap();
        let first = store
            .append(id, "message", json!({"type": "user", "payload": "first"}))
            .unwrap();
        let second = store
            .append(id, "message", json!({"type": "user", "payload": "second"}))
            .unwrap();
        store.fork(id, first.id).unwrap();

        let error = session
            .set_entry_label(second.id, Some("off branch".to_owned()))
            .unwrap_err();
        assert!(error.to_string().contains("not on the active branch"));
    }

    #[test]
    fn reload_context_files_rebuilds_the_next_prompt() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("AGENTS.md"), "first instructions\n").unwrap();
        let mut config = run_config(&workspace);
        config.no_context_files = false;
        config.system_prompt = Some("base prompt".to_owned());
        config.append_system_prompt = vec!["appended prompt".to_owned()];
        config.agent_user_dir = workspace.join(".vanora/agents");
        let mut session = AgentSession::new(config).unwrap();

        let prompt = session.system_prompt_with_skills();
        assert!(prompt.contains("base prompt"));
        assert!(prompt.contains("appended prompt"));
        assert!(prompt.contains("first instructions"));
        assert!(!session.reload_context_files().unwrap());

        std::fs::write(workspace.join("AGENTS.md"), "second instructions\n").unwrap();
        assert!(session.reload_context_files().unwrap());
        let prompt = session.system_prompt_with_skills();
        assert!(prompt.contains("second instructions"));
        assert!(!prompt.contains("first instructions"));
        assert!(prompt.contains("appended prompt"));
        assert!(
            session
                .subagent_config
                .system_prompt
                .contains("second instructions")
        );
        assert!(!session.reload_context_files().unwrap());

        let mut disabled = run_config(&workspace);
        disabled.no_context_files = true;
        let mut disabled = AgentSession::new(disabled).unwrap();
        assert!(!disabled.reload_context_files().unwrap());
        assert!(
            !disabled
                .system_prompt_with_skills()
                .contains("second instructions")
        );
    }

    #[test]
    fn session_credential_type_prefers_the_resolved_kind_and_never_guesses_an_explicit_key() {
        assert_eq!(
            session_credential_type("openai", false, Some("oauth")).unwrap(),
            Some("oauth".to_owned())
        );
        assert_eq!(
            session_credential_type("openai", true, Some("oauth")).unwrap(),
            None,
            "an explicit API key replaces the stored credential, so its kind stays unknown"
        );
    }

    #[test]
    fn model_info_adds_the_credential_kind_only_when_it_is_known() {
        let model = model_record_for_identity("openai", "gpt-4o-mini").unwrap();
        let known = model_info_value(
            model.as_ref(),
            "openai",
            "gpt-4o-mini",
            Some("openai-responses"),
            Some("oauth"),
        )
        .unwrap();
        assert_eq!(known["id"], "gpt-4o-mini");
        assert_eq!(known["api"], "openai-responses");
        assert_eq!(known["credentialType"], "oauth");

        let unknown = model_info_value(
            model.as_ref(),
            "openai",
            "gpt-4o-mini",
            Some("openai-responses"),
            None,
        )
        .unwrap();
        assert_eq!(unknown["id"], "gpt-4o-mini");
        assert!(unknown.get("credentialType").is_none());
    }

    #[test]
    fn session_model_info_omits_the_credential_kind_for_an_explicit_api_key() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.api_key_override = Some("test-key".to_owned());
        let session = AgentSession::new(config).unwrap();

        let info = session.model_info().unwrap();
        assert_eq!(info["id"], "gpt-4o-mini");
        assert!(info.get("credentialType").is_none());
    }

    fn metered_session_title() -> crate::runtime::SessionTitle {
        crate::runtime::SessionTitle {
            title: "Fix the parser".to_owned(),
            usage: Some(crate::runtime::ProviderUsage {
                input_tokens: 120,
                output_tokens: 8,
                ..Default::default()
            }),
            provider: "openai".to_owned(),
            model: "gpt-4o-mini".to_owned(),
        }
    }

    #[tokio::test]
    async fn late_title_usage_follows_the_saved_session_when_its_tab_changes() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut session =
            AgentSession::create(run_config(directory.path()), store.clone()).unwrap();
        let id = session.session_id().unwrap();
        let original = session.session_title_source().unwrap();
        let usage = original.pending_usage(metered_session_title());
        session.persist_pending_for_test().unwrap();
        session.new_session(None).unwrap();
        assert!(!usage.record(&mut session).unwrap());
        let writer = store.try_session_writer(id).unwrap();
        drop(usage);
        let output = || {
            compute_session_stats(&store.load(id).unwrap(), Some(id))
                .tokens
                .output
        };
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(output(), 0, "the current writer finishes first");
        drop(writer);
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while output() == 0 {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(output(), 8);
        assert_eq!(session.session_stats().tokens.output, 0);
        assert!(!store.session_path(session.session_id().unwrap()).exists());

        let draft = session
            .session_title_source()
            .unwrap()
            .pending_usage(metered_session_title());
        let draft_id = session.session_id().unwrap();
        drop(session);
        drop(draft);
        assert!(
            !store.session_path(draft_id).exists(),
            "closing a draft keeps it unsaved"
        );
    }

    #[test]
    fn title_usage_is_written_once_on_idle_or_when_the_tab_closes() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        for close_first in [false, true] {
            let mut session =
                AgentSession::create(run_config(directory.path()), store.clone()).unwrap();
            let id = session.session_id().unwrap();
            let usage = session
                .session_title_source()
                .unwrap()
                .pending_usage(metered_session_title());
            session.persist_pending_for_test().unwrap();
            if !close_first {
                assert!(usage.record(&mut session).unwrap());
                assert!(!usage.record(&mut session).unwrap());
            }
            drop(session);
            drop(usage);
            let saved = store.load(id).unwrap();
            assert_eq!(compute_session_stats(&saved, Some(id)).tokens.output, 8);
        }

        let session = AgentSession::create(run_config(directory.path()), store.clone()).unwrap();
        let id = session.session_id().unwrap();
        session.persist_pending_for_test().unwrap();
        let usage = session
            .session_title_source()
            .unwrap()
            .pending_usage(metered_session_title());
        store.delete_session(id).unwrap();
        drop(usage);
        assert!(
            !store.session_path(id).exists(),
            "a deleted session stays deleted"
        );
    }

    #[test]
    fn an_unnamed_session_is_titled_once_and_never_over_its_own_name() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        let source = session
            .session_title_source()
            .expect("a new unnamed session wants a title");
        let title = metered_session_title();
        assert!(source.apply(&title).unwrap());
        assert_eq!(session.session_name().as_deref(), Some("Fix the parser"));
        assert!(
            session.session_title_source().is_none(),
            "a named session wants no title"
        );
        // The title's tokens count toward the session's usage.
        let before = session.session_stats().tokens.output;
        session.record_session_title(&title).unwrap();
        assert_eq!(session.session_stats().tokens.output, before + 8);

        // A name the reader gave while the title was written stays.
        let other = AgentSession::new(run_config(directory.path())).unwrap();
        let source = other.session_title_source().unwrap();
        other.set_session_name("Mine").unwrap();
        assert!(!source.apply(&title).unwrap());
        assert_eq!(other.session_name().as_deref(), Some("Mine"));

        let mut replaced = AgentSession::new(run_config(directory.path())).unwrap();
        let source = replaced.session_title_source().unwrap();
        replaced.new_session(None).unwrap();
        assert!(!source.apply(&title).unwrap());
        assert_eq!(replaced.session_name(), None);

        let store = SessionStore::project(directory.path());
        let saved = AgentSession::create(run_config(directory.path()), store.clone()).unwrap();
        let source = saved.session_title_source().unwrap();
        saved.persist_pending_for_test().unwrap();
        let id = saved.session_id().unwrap();
        SessionStore::project(directory.path())
            .set_display_name(id, "From another window")
            .unwrap();
        assert!(!source.apply(&title).unwrap());
        assert_eq!(saved.session_name().as_deref(), Some("From another window"));
        assert_eq!(
            store.load(id).unwrap().display_name(),
            Some("From another window")
        );
    }

    #[test]
    fn new_session_updates_initial_axes_and_branch_navigation_revokes_session_grants() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::FullAccess);
        let mut session = AgentSession::create(config, store).unwrap();

        let read_only = crate::runtime::permissions::PermissionAxes {
            sandbox_mode: crate::runtime::permissions::SandboxMode::ReadOnly,
            approval: crate::runtime::permissions::ApprovalPolicy::OnRequest,
            auto_review: false,
        };
        session.set_permission_axes(read_only).unwrap();
        session.new_session(None).unwrap();
        // Refreshing the new session (which has no permission_state entry) must
        // keep the downgraded axes instead of escalating back to FullAccess.
        session.refresh_from_active_branch().unwrap();
        assert_eq!(
            session.permission_axes().sandbox_mode,
            read_only.sandbox_mode
        );

        // Changing permissions via branch runtime decoding revokes session grants.
        session
            .set_permission_preset(PermissionPreset::FullAccess)
            .unwrap();
        session
            .session_allowed_tools
            .insert("Bash(ls:*)".to_owned());
        session.apply_session_navigation(None, Vec::new()).unwrap();
        session.refresh_from_active_branch().unwrap();
        assert_eq!(
            session.permission_axes().sandbox_mode,
            read_only.sandbox_mode
        );
        assert!(
            session.session_allowed_tools.is_empty(),
            "navigating to a branch with different permissions must revoke session grants"
        );
    }
}
