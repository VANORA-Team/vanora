//! `AgentSession` tests that span construction, persistence, settings,
//! goals, forks, and model switching.

use super::*;

#[cfg(test)]
mod session_initialization_tests {
    use super::*;
    use crate::runtime::classifier::test_support::{MockResponse, MockTransport};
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
            project: None,
        }
    }

    fn tool_session(
        root: &Path,
        mode: ToolExecutionMode,
        responses: Vec<MockResponse>,
    ) -> Result<(AgentSession, Arc<MockTransport>)> {
        let (config, transport) = tool_config(root, mode, responses)?;
        Ok((AgentSession::new(config)?, transport))
    }

    fn tool_config(
        root: &Path,
        mode: ToolExecutionMode,
        responses: Vec<MockResponse>,
    ) -> Result<(RunConfig, Arc<MockTransport>)> {
        let transport = MockTransport::with_responses(responses);
        let mut config = run_config(root);
        config.provider = "groq".parse()?;
        config.api = Some(ProviderApi::OpenAiCompletions);
        config.permission_preset = Some(PermissionPreset::FullAccess);
        config.tool_execution_mode = mode;
        config.request_options.http_transport = Some(transport.clone());
        Ok((config, transport))
    }

    fn completion(delta: Value) -> MockResponse {
        let reason = if delta.get("tool_calls").is_some() {
            "tool_calls"
        } else {
            "stop"
        };
        let chunk = json!({"id":"fixture-tool","object":"chat.completion.chunk","model":"gpt-4o-mini",
            "choices":[{"index":0,"delta":delta,"finish_reason":reason}]});
        MockResponse::new(200, format!("data: {chunk}\n\ndata: [DONE]\n\n"))
    }

    fn call_tool(id: &str, name: &str, input: Value) -> MockResponse {
        completion(
            json!({"tool_calls":[{"index":0,"id":id,"type":"function","function":{
                "name":name,"arguments":input.to_string()
            }}]}),
        )
    }

    fn init_checkpoint_workspace(root: &Path) -> Result<()> {
        anyhow::ensure!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(root)
                .status()?
                .success(),
            "could not initialize checkpoint workspace"
        );
        Ok(())
    }

    fn checkpoint_write(path: &str) -> [MockResponse; 2] {
        [
            call_tool("write", "write", json!({"path":path,"content":"written"})),
            completion(json!({"content":"Created"})),
        ]
    }

    #[tokio::test]
    async fn checkpoint_lock_failure_warns_and_tools_still_run() -> Result<()> {
        use crate::runtime::checkpoint_snapshot::WorkspaceSnapshots;

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init_checkpoint_workspace(root)?;
        let (config, _) = tool_config(
            root,
            ToolExecutionMode::Sequential,
            checkpoint_write("result.txt").into(),
        )?;
        let store = SessionStore::project(root);
        let mut session = AgentSession::create(config, store.clone())?;
        let storage = store.sessions_dir().join(".checkpoints");
        let workspace = WorkspaceSnapshots::discover(root.to_path_buf(), &storage)?
            .context("missing checkpoint workspace")?;
        std::fs::create_dir_all(workspace.journal().with_file_name("workspace.lock"))?;

        let mut events = Vec::new();
        session
            .prompt("Write a file".into(), &mut |event| {
                events.push(event);
                Ok(())
            })
            .await?;
        assert_eq!(std::fs::read_to_string(root.join("result.txt"))?, "written");
        assert_eq!(
            events.iter().filter(|event| matches!(event, AgentEvent::Warning { message } if message.contains("checkpoint"))).count(),
            1
        );
        assert!(!events.iter().any(|event| matches!(
            event,
            AgentEvent::AgentError { .. }
                | AgentEvent::TurnEnd {
                    error_message: Some(_),
                    ..
                }
        )));
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn overlapping_checkpoint_batches_do_not_record_each_others_writes() -> Result<()> {
        use crate::protocol::{CheckpointOptions, CheckpointReply, CheckpointScope};

        let directory = tempfile::tempdir()?;
        let root = directory.path();
        init_checkpoint_workspace(root)?;
        let store = SessionStore::project(root);
        let session = |responses| -> Result<_> {
            let (config, _) = tool_config(root, ToolExecutionMode::Sequential, responses)?;
            AgentSession::create(config, store.clone())
        };
        let mut first = session(
            checkpoint_write("first.txt")
                .into_iter()
                .chain(checkpoint_write("later.txt"))
                .collect(),
        )?;
        let mut second = session(checkpoint_write("second.txt").into())?;
        let (started, wait_for_start) = tokio::sync::oneshot::channel();
        let (release, wait_for_release) = std::sync::mpsc::channel();
        let first = tokio::spawn(async move {
            let mut started = Some(started);
            first
                .prompt("First".into(), &mut move |event| {
                    if matches!(event, AgentEvent::ToolCallStart { .. })
                        && let Some(started) = started.take()
                    {
                        started
                            .send(())
                            .map_err(|()| anyhow::anyhow!("test stopped"))?;
                        wait_for_release.recv()?;
                    }
                    Ok(())
                })
                .await?;
            Ok::<_, anyhow::Error>(first)
        });
        let second_result = match wait_for_start.await {
            Ok(()) => second.prompt("Second".into(), &mut |_| Ok(())).await,
            Err(error) => Err(error.into()),
        };
        let _ = release.send(());
        let mut first = first.await??;
        second_result?;
        assert!(root.join("first.txt").is_file());
        assert!(root.join("second.txt").is_file());

        let mut warnings = Vec::new();
        first
            .prompt("Later".into(), &mut |event| {
                if let AgentEvent::Warning { message } = event {
                    warnings.push(message);
                }
                Ok(())
            })
            .await?;
        let CheckpointReply::List { points } = first.checkpoint(CheckpointOptions::List).await?
        else {
            panic!("expected checkpoint list")
        };
        assert_eq!(points.len(), 2);
        assert!(!points[1].files, "overlap cannot be restored: {points:?}");
        let CheckpointReply::List { points: other } =
            second.checkpoint(CheckpointOptions::List).await?
        else {
            panic!("expected checkpoint list")
        };
        assert_eq!(other.len(), 1);
        assert!(!other[0].files, "overlap cannot be restored: {other:?}");
        let preview = first
            .checkpoint(CheckpointOptions::Restore {
                target_id: points[0].id.clone(),
                scope: CheckpointScope::Files,
                confirmation: None,
            })
            .await?;
        let CheckpointReply::Confirm { files, .. } = preview else {
            panic!("expected a file restore for the isolated batch: {preview:?}, {warnings:?}")
        };
        assert_eq!(
            files.into_iter().map(|file| file.path).collect::<Vec<_>>(),
            ["later.txt"]
        );
        Ok(())
    }

    // Exercise real tool dispatch, including recovery of the previous branch after reopening.
    #[cfg(unix)]
    #[tokio::test]
    async fn checkpoint_restore_protects_external_edits_and_preserves_return_points() -> Result<()>
    {
        use crate::protocol::{CheckpointOptions, CheckpointReply, CheckpointScope};
        let directory = tempfile::tempdir()?;
        let root = directory.path();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(root)
                .status()?
                .success()
        );
        let mut config = run_config(root);
        config.provider = "groq".parse()?;
        config.api = Some(ProviderApi::OpenAiCompletions);
        config.permission_preset = Some(PermissionPreset::FullAccess);
        config.request_options.http_transport = Some(MockTransport::with_responses(vec![
            call_tool("create", "write", json!({"path":"a.txt","content":"first"})),
            completion(json!({"content":"Created"})),
            call_tool("rename", "bash", json!({"command":"mv a.txt b.txt"})),
            completion(json!({"content":"Moved"})),
        ]));
        let store = SessionStore::project(root);
        let mut session = AgentSession::create(config.clone(), store.clone())?;
        let id = session.session_id().context("missing session")?;
        session.prompt("Create".into(), &mut |_| Ok(())).await?;
        session.prompt("Move".into(), &mut |_| Ok(())).await?;
        let a = root.join("a.txt");
        let b = root.join("b.txt");
        assert_eq!(std::fs::read_to_string(&b)?, "first");
        let CheckpointReply::List { points } = session.checkpoint(CheckpointOptions::List).await?
        else {
            panic!("no points")
        };
        assert_eq!(
            points.iter().map(|p| p.label.as_str()).collect::<Vec<_>>(),
            ["Move", "Create"]
        );
        assert!(points.iter().all(|p| p.files), "{points:?}");
        let restore = |target_id: &str, scope, confirmation| CheckpointOptions::Restore {
            target_id: target_id.into(),
            scope,
            confirmation,
        };
        let request = |confirmation| restore(&points[0].id, CheckpointScope::Both, confirmation);
        let preview = session.checkpoint(request(None)).await?;
        let CheckpointReply::Confirm {
            confirmation,
            files,
            ..
        } = preview
        else {
            panic!("{preview:?}")
        };
        assert_eq!(files.len(), 2);
        std::fs::write(&b, "external")?;
        assert!(
            matches!(session.checkpoint(request(Some(confirmation.clone()))).await?,CheckpointReply::Conflict{paths,..} if paths==["b.txt"])
        );
        assert!(!a.exists());
        assert_eq!(std::fs::read_to_string(&b)?, "external");
        std::fs::write(&b, "first")?;
        std::fs::write(root.join("unrelated"), "keep")?;
        assert!(
            matches!(session.checkpoint(request(Some(confirmation))).await?,CheckpointReply::Applied{files:2,prompt:Some(prompt)} if prompt.text=="Move")
        );
        assert_eq!(std::fs::read_to_string(&a)?, "first");
        assert!(!b.exists());
        drop(session);
        let mut session = AgentSession::resume(config, store, id)?;
        let CheckpointReply::List { points: restored } =
            session.checkpoint(CheckpointOptions::List).await?
        else {
            panic!("no return point")
        };
        let prior = &restored[0].id;
        assert_eq!(session.messages.len(), 4);
        for (target, scope, files) in [
            (prior, CheckpointScope::Both, 2),
            (&points[1].id, CheckpointScope::Files, 1),
        ] {
            let preview = session.checkpoint(restore(target, scope, None)).await?;
            let CheckpointReply::Confirm { confirmation, .. } = preview else {
                panic!("{preview:?}")
            };
            let reply = session
                .checkpoint(restore(target, scope, Some(confirmation)))
                .await?;
            assert!(
                matches!(reply,CheckpointReply::Applied{files:n,prompt:None} if n==files),
                "{reply:?}"
            );
            assert_eq!(session.messages.len(), 8);
            assert_eq!(b.exists(), scope == CheckpointScope::Both);
            assert!(!a.exists());
        }
        assert_eq!(std::fs::read_to_string(root.join("unrelated"))?, "keep");
        Ok(())
    }

    #[tokio::test]
    async fn steering_after_generation_waits_for_serial_tool_results() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (mut session, transport) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![
                call_tool(
                    "write-file",
                    "write",
                    json!({"path":"result.txt","content":"written"}),
                ),
                completion(json!({"content":"Revised"})),
            ],
        )?;
        let queue = session.queue_handle();
        let mut events = Vec::new();
        session
            .prompt("Write a file".into(), &mut |event| {
                match event {
                    AgentEvent::MessageEnd { message } if message["stopReason"] == "toolUse" => {
                        queue.steer("Summarize the result");
                    }
                    AgentEvent::ToolCallStart { id, .. } => events.push((id, None)),
                    AgentEvent::ToolCallEnd { id, is_error, .. } => {
                        events.push((id, Some(is_error)))
                    }
                    AgentEvent::AgentCancelled => panic!("steering cancelled the run"),
                    _ => {}
                }
                Ok(())
            })
            .await?;
        assert_eq!(
            std::fs::read_to_string(directory.path().join("result.txt"))
                .context("the completed tool call must run before steering takes effect")?,
            "written"
        );
        assert_eq!(
            events,
            [
                ("write-file".into(), None),
                ("write-file".into(), Some(false))
            ]
        );
        let request = transport.request_body(1);
        let messages = request["messages"].as_array().unwrap();
        let [.., result, steer] = messages.as_slice() else {
            panic!("expected a tool result followed by the steer: {request}");
        };
        assert_eq!(result["tool_call_id"], "write-file");
        assert_eq!(steer["content"], "Summarize the result");
        Ok(())
    }

    #[tokio::test]
    async fn cancelling_mid_thinking_persists_streamed_thinking_and_keeps_next_turn_clean()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let turn1 = {
            let thinking_chunk = json!({
                "id": "fixture-turn1",
                "object": "chat.completion.chunk",
                "model": "gpt-4o-mini",
                "choices": [{"index": 0, "delta": {"reasoning_content": "First thinking chain"}, "finish_reason": null}]
            });
            let tool_chunk = json!({
                "id": "fixture-turn1",
                "object": "chat.completion.chunk",
                "model": "gpt-4o-mini",
                "choices": [{
                    "index": 0,
                    "delta": {
                        "tool_calls": [{
                            "index": 0,
                            "id": "write-1",
                            "type": "function",
                            "function": {
                                "name": "write",
                                "arguments": json!({"path": "note.txt", "content": "saved"}).to_string()
                            }
                        }]
                    },
                    "finish_reason": "tool_calls"
                }]
            });
            MockResponse::new(
                200,
                format!("data: {thinking_chunk}\n\ndata: {tool_chunk}\n\ndata: [DONE]\n\n"),
            )
        };
        let turn2_stalled = {
            let thinking_chunk = json!({
                "id": "fixture-turn2",
                "object": "chat.completion.chunk",
                "model": "gpt-4o-mini",
                "choices": [{"index": 0, "delta": {"reasoning_content": "Second thinking chain"}, "finish_reason": null}]
            });
            MockResponse::new(200, format!("data: {thinking_chunk}\n\n")).stalled_after()
        };
        let turn3 = {
            let thinking_chunk = json!({
                "id": "fixture-turn3",
                "object": "chat.completion.chunk",
                "model": "gpt-4o-mini",
                "choices": [{"index": 0, "delta": {"reasoning_content": "Third thinking chain"}, "finish_reason": null}]
            });
            let text_chunk = json!({
                "id": "fixture-turn3",
                "object": "chat.completion.chunk",
                "model": "gpt-4o-mini",
                "choices": [{"index": 0, "delta": {"content": "Final reply"}, "finish_reason": "stop"}]
            });
            MockResponse::new(
                200,
                format!("data: {thinking_chunk}\n\ndata: {text_chunk}\n\ndata: [DONE]\n\n"),
            )
        };
        let (mut session, transport) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![turn1, turn2_stalled, turn3],
        )?;
        let cancellation = CancellationToken::new();
        let mut saw_second_thinking = false;
        session
            .prompt_with_cancel("Start task".into(), &cancellation, &mut |event| {
                if let AgentEvent::AssistantStream {
                    event: AssistantStreamEvent::ThinkingDelta { delta, .. },
                } = event
                    && delta.contains("Second thinking chain")
                {
                    saw_second_thinking = true;
                    cancellation.cancel();
                }
                Ok(())
            })
            .await?;
        assert!(
            saw_second_thinking,
            "second turn thinking delta must stream"
        );

        let history = crate::runtime::session_rpc::session_history_response(
            &crate::protocol::RpcCommand::GetMessages {
                id: None,
                limit: Some(50),
            },
            session.session_read_handle().as_ref(),
            None,
            crate::runtime::session_rpc::SessionHistoryFormat::VanoraWebSocket,
        )
        .expect("get_messages response");
        let messages = history
            .data
            .expect("get_messages payload")
            .get("messages")
            .and_then(Value::as_array)
            .cloned()
            .expect("persisted messages array");
        let assistants: Vec<&Value> = messages
            .iter()
            .filter(|message| message["type"] == "assistant")
            .collect();
        assert_eq!(
            assistants.len(),
            2,
            "expected completed and aborted turns: {assistants:?}"
        );
        let thinking_texts = |assistant: &Value| -> Vec<String> {
            assistant["payload"]["replay"]["content"]
                .as_array()
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter(|block| block["type"] == "thinking")
                        .filter_map(|block| block["thinking"].as_str().map(str::to_owned))
                        .collect()
                })
                .unwrap_or_default()
        };
        assert_eq!(thinking_texts(assistants[0]), vec!["First thinking chain"]);
        assert_eq!(assistants[1]["payload"]["stop_reason"], "aborted");
        assert_eq!(
            thinking_texts(assistants[1]),
            vec!["Second thinking chain"],
            "aborted turn must persist its streamed thinking block: {}",
            assistants[1]
        );

        let mut next_thinking = String::new();
        session
            .prompt("Follow up".into(), &mut |event| {
                if let AgentEvent::AssistantStream {
                    event: AssistantStreamEvent::ThinkingDelta { delta, .. },
                } = event
                {
                    next_thinking.push_str(&delta);
                }
                Ok(())
            })
            .await?;
        assert_eq!(next_thinking, "Third thinking chain");
        assert!(
            !transport
                .request_body(2)
                .to_string()
                .contains("Second thinking chain"),
            "aborted assistant message must not be sent upstream on the next turn"
        );
        let final_assistant = session
            .messages
            .iter()
            .rev()
            .find(|message| matches!(message, crate::runtime::model::Message::Assistant { .. }))
            .expect("final assistant message");
        let crate::runtime::model::Message::Assistant {
            text,
            replay: Some(replay),
            ..
        } = final_assistant
        else {
            panic!("expected assistant replay message");
        };
        assert_eq!(text, "Final reply");
        assert!(replay.content.iter().any(|block| matches!(
            block,
            crate::runtime::model::PiAssistantContent::Thinking(thinking)
                if thinking.thinking == "Third thinking chain"
        )));
        Ok(())
    }

    // The fixture never releases stdin until it has seen the replacement request.
    // A natural yield would also report a running process, so check the handoff
    // while the only event waking the blocked prompt is the user's steer.
    #[cfg(unix)]
    #[tokio::test]
    async fn steering_yields_a_live_shell_to_the_next_request() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (mut session, transport) = tool_session(
            directory.path(),
            ToolExecutionMode::Parallel,
            vec![
                call_tool(
                    "shell",
                    "bash",
                    json!({
                        "command":"printf 'fixture-ready\\n'; IFS= read -r line; printf 'finished:%s' \"$line\"",
                        "yieldMs":30000,
                    }),
                ),
                completion(json!({"content":"Revised"})),
                completion(json!({"content":"Followed up"})),
            ],
        )?;
        let queue = session.queue_handle();
        queue.enable_background_input();
        let ready = tokio::sync::Notify::new();
        let (ended, mut results) = tokio::sync::mpsc::unbounded_channel();
        let mut sink = |event| {
            match event {
                AgentEvent::ToolCallOutput { id, delta, .. }
                    if id == "shell" && delta.contains("fixture-ready") =>
                {
                    ready.notify_one()
                }
                AgentEvent::ToolCallEnd {
                    id,
                    details,
                    is_error,
                    content,
                    ..
                } => {
                    assert_eq!(id, "shell");
                    assert!(!is_error, "{content}");
                    ended.send(details.unwrap())?;
                }
                AgentEvent::AgentCancelled => panic!("steer aborted the prompt"),
                _ => {}
            }
            Ok(())
        };
        let details = {
            let run = session.prompt("Start the shell".into(), &mut sink);
            tokio::pin!(run);
            tokio::select! {
                biased;
                result = &mut run => panic!("shell never waited for input: {result:?}"),
                () = ready.notified() => {}
            }
            queue.follow_up("After the reply");
            assert!(futures_util::poll!(&mut run).is_pending());
            assert!(results.is_empty(), "follow-up interrupted bash");
            queue.steer("Change direction");
            let outcome = futures_util::poll!(&mut run);
            let details = results
                .try_recv()
                .expect("steering must release the foreground wait without another process event");
            match outcome {
                std::task::Poll::Ready(result) => result?,
                std::task::Poll::Pending => run.await?,
            }
            details
        };
        assert_eq!(details["status"], "running");
        assert_eq!(details["completionNotification"], true);
        let id = details["sessionId"]
            .as_str()
            .context("missing session ID")?;
        let request = transport.request_body(1);
        let messages = request["messages"].as_array().unwrap();
        let tools: Vec<_> = messages.iter().filter(|m| m["role"] == "tool").collect();
        let [result] = tools.as_slice() else {
            panic!("{request}")
        };
        assert_eq!(result["tool_call_id"], "shell");
        let output = result["content"].as_str().unwrap();
        assert!(
            output.contains("fixture-ready")
                && output.contains(&format!("running with session ID {id}")),
            "{output}"
        );
        assert_eq!(messages.last().unwrap()["content"], "Change direction");
        assert!(!request["messages"].to_string().contains("After the reply"));
        assert!(
            transport.request_body(2)["messages"]
                .to_string()
                .contains("After the reply")
        );
        assert!(
            session
                .background_processes()
                .iter()
                .any(|p| p.session_id == id && p.is_running())
        );
        let executor = &session.command_executor;
        let mut snapshot = executor.write_session(id, b"hello\n".to_vec()).await?;
        let completion = queue.next_background_input().await;
        assert!(
            matches!(completion, BackgroundInput::ProcessCompleted { session_id, exit_code: Some(0), .. } if session_id == id)
        );
        let last = executor.read_session(id, std::time::Duration::ZERO).await?;
        snapshot.stdout.extend(last.stdout);
        assert_eq!(snapshot.stdout, b"finished:hello");
        assert_eq!(
            last.status,
            ToolCommandSessionStatus::Exited { exit_code: Some(0) }
        );
        Ok(())
    }

    #[tokio::test]
    async fn compact_tools_load_for_the_next_request_and_survive_resume() -> Result<()> {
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
                    json!({"type":"tool_use","id":"early","name":"tool_call","input":{"name":"todo","arguments":{"todos":[]}}}),
                ],
                "tool_use",
            ),
            response(
                &[
                    json!({"type":"tool_use","id":"malformed","name":"tool_call","input":{}}),
                    json!({"type":"tool_use","id":"incomplete","name":"tool_call","input":{"name":"todo","arguments":{}}}),
                    json!({"type":"tool_use","id":"nested","name":"tool_call","input":{"name":"todo","arguments":{"todos":[{"title":"Step","status":"bad-status"}]}}}),
                    json!({"type":"tool_use","id":"checklist","name":"tool_call","input":{"name":"todo","arguments":{"todos":[]}}}),
                ],
                "tool_use",
            ),
            response(&[json!({"type":"text","text":"Done."})], "end_turn"),
            response(
                &[
                    json!({"type":"tool_use","id":"again","name":"tool_call","input":{"name":"todo","arguments":{"todos":[]}}}),
                ],
                "tool_use",
            ),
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
        let mut rejected = Vec::new();
        let mut checklist_executed = false;
        session
            .prompt("Find the checklist tool.".into(), &mut |event| {
                if let AgentEvent::ToolCallEnd {
                    id,
                    name,
                    is_error,
                    content,
                    details,
                    ..
                } = event
                {
                    match id.as_str() {
                        "early" => early_rejected = is_error && content.contains("tool_search"),
                        "malformed" | "incomplete" | "nested"
                            if is_error && name == "tool_call" =>
                        {
                            rejected.push((id, content, details.unwrap_or_default()));
                        }
                        "checklist" => checklist_executed = !is_error,
                        _ => {}
                    }
                }
                Ok(())
            })
            .await?;
        // The tool a search found is offered from the next request on, not in the
        // turn that searched for it.
        assert!(early_rejected);
        // Recovery guidance must reach the model, and the caller must be able to
        // distinguish rejected arguments from an error inside the target tool.
        for (id, code, field) in [
            ("malformed", "invalid_envelope", "name and arguments"),
            ("incomplete", "schema_mismatch", "arguments.todos"),
            ("nested", "schema_mismatch", "arguments.todos[0].status"),
        ] {
            let (_, content, details) = rejected
                .iter()
                .find(|(key, ..)| key == id)
                .with_context(|| format!("{id} was not rejected before dispatch"))?;
            assert!(
                content.contains(field) && content.contains("todos"),
                "{content}"
            );
            assert!(!content.contains("bad-status"));
            assert_eq!(details["errorCode"], code);
            assert_eq!(details["execution"], "not_started");
        }
        assert!(checklist_executed);
        let initial = answers.request_body(0);
        assert!(
            initial["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"] == "tool_call")
        );
        assert_eq!(answers.request_body(1)["tools"], initial["tools"]);
        let mut resumed = AgentSession::resume(config, store, id)?;
        let mut repeated = false;
        resumed
            .prompt("Continue.".into(), &mut |event| {
                if let AgentEvent::ToolCallEnd {
                    id, name, is_error, ..
                } = event
                    && id == "again"
                {
                    repeated = name == "todo" && !is_error;
                }
                Ok(())
            })
            .await?;
        assert!(repeated);
        assert_eq!(answers.request_body(3)["tools"], initial["tools"]);
        Ok(())
    }

    // A repeated rejection spans model requests. Calls in the same batch cannot
    // have seen one another's feedback, and a corrected call must still run.
    #[tokio::test]
    async fn repeated_deferred_argument_errors_guide_a_correction() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (mut session, transport) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![
                call_tool("find", "tool_search", json!({"query":"todo"})),
                call_tool(
                    "first",
                    "tool_call",
                    json!({"name":"todo", "arguments":{"todos":true}}),
                ),
                call_tool(
                    "repeat",
                    "tool_call",
                    json!({"name":"todo", "arguments":{"todos":true}}),
                ),
                call_tool(
                    "corrected",
                    "tool_call",
                    json!({"name":"todo", "arguments":"{\"todos\":[]}"}),
                ),
                completion(json!({"content":"Done"})),
            ],
        )?;
        let mut corrected = false;
        let mut repeated = Vec::new();
        session
            .prompt("Update the checklist.".into(), &mut |event| {
                if let AgentEvent::ToolCallEnd {
                    id,
                    name,
                    is_error,
                    details,
                    ..
                } = event
                {
                    if is_error
                        && let Some(details) = details
                        && details["repeated"] == true
                    {
                        repeated.push(id.clone());
                    }
                    if id == "corrected" {
                        corrected = !is_error && name == "todo";
                    }
                }
                Ok(())
            })
            .await?;
        assert_eq!(repeated, ["repeat"]);
        assert!(corrected);
        let request = transport.request_body(3);
        let feedback = request["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_str()
            .unwrap();
        assert!(
            feedback.contains("arguments.todos") && feedback.contains("select:todo"),
            "{feedback}"
        );
        Ok(())
    }

    // A model that ends its turn with part of its plan undone hears about it from the session,
    // once. Without that, the plan was forgotten as soon as the model wrote a summary.
    #[tokio::test]
    async fn a_run_does_not_end_with_open_steps_unnoticed() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let checklist = |second: &str| {
            json!({"name":"todo", "arguments":{"todos":[
                {"title":"Fix the parser","status":"completed"},
                {"title":"Fix the printer","status":second},
            ]}})
        };
        let (mut session, transport) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![
                call_tool("find", "tool_search", json!({"query":"todo"})),
                call_tool("plan", "tool_call", checklist("pending")),
                completion(json!({"content":"The parser is fixed."})),
                call_tool("done", "tool_call", checklist("completed")),
                completion(json!({"content":"Both are fixed."})),
            ],
        )?;
        session
            .prompt("Fix the parser and the printer.".into(), &mut |_| Ok(()))
            .await?;
        let request = transport.request_body(3);
        let reminder =
            request["messages"].as_array().unwrap().last().unwrap()["content"].to_string();
        assert!(
            reminder.contains("[pending] Fix the printer") && !reminder.contains("Fix the parser"),
            "{reminder}"
        );
        assert_eq!(transport.request_count(), 5, "a finished plan ends the run");
        Ok(())
    }

    // Unknown fields must not silently change a call's meaning, and a conditional
    // schema must reject an incomplete assignment before the target handles it.
    // Both the ordinary function-call path and the deferred bridge must accept
    // the same lossless argument coercions.
    #[tokio::test]
    async fn model_tool_arguments_follow_the_discovered_contract() -> Result<()> {
        let directory = tempfile::tempdir()?;
        std::fs::write(directory.path().join("note.txt"), "first\nsecond\n")?;
        std::fs::write(directory.path().join("other.txt"), "other\n")?;
        let (mut session, _) = tool_session(
            directory.path(),
            ToolExecutionMode::Parallel,
            vec![
                call_tool(
                    "search",
                    "tool_search",
                    json!({"query":"select:ls,agent,workflow"}),
                ),
                call_tool(
                    "misspelled",
                    "tool_call",
                    json!({"name":"ls","arguments":{"path":".","limt":1}}),
                ),
                call_tool(
                    "mixed_modes",
                    "tool_call",
                    json!({"name":"agent","arguments":{
                        "agent":"explorer", "task":"Inspect", "tasks":[]
                    }}),
                ),
                call_tool(
                    "unknown_nested",
                    "tool_call",
                    json!({"name":"agent","arguments":{
                        "tasks":[{"agent":"explorer","isolation":"direct","task":"Inspect","activeForm":"Inspecting"}]
                    }}),
                ),
                call_tool(
                    "ls_corrected",
                    "tool_call",
                    json!({"name":"ls","arguments":{"path":".","limit":"1"}}),
                ),
                call_tool(
                    "read_wrong",
                    "read",
                    json!({"path":"note.txt","offest":2,"limit":1}),
                ),
                call_tool(
                    "read_corrected",
                    "read",
                    json!({"path":"note.txt","offset":"2","limit":1}),
                ),
                call_tool(
                    "legacy_workflow",
                    "tool_call",
                    json!({"name":"workflow","arguments":{"code":"return 'legacy workflow';","yield_time_ms":120000}}),
                ),
                completion(json!({"content":"Done"})),
            ],
        )?;
        let mut results = std::collections::HashMap::new();
        session
            .prompt("Inspect the fixture".into(), &mut |event| {
                if let AgentEvent::ToolCallEnd {
                    id,
                    is_error,
                    content,
                    details,
                    ..
                } = event
                {
                    results.insert(id, (is_error, content, details));
                }
                Ok(())
            })
            .await?;
        for id in ["misspelled", "mixed_modes", "unknown_nested"] {
            let (is_error, content, details) = &results[id];
            assert!(*is_error, "{id} accepted: {content}");
            let details = details.as_ref().context("missing validation details")?;
            assert_eq!(details["errorCode"], "schema_mismatch", "{id}: {content}");
            assert_eq!(details["execution"], "not_started");
            assert!(content.contains("arguments"), "{content}");
        }
        assert!(results["read_wrong"].0, "unknown read parameter accepted");
        assert!(
            !results["read_corrected"].0,
            "{}",
            results["read_corrected"].1
        );
        assert!(results["read_corrected"].1.starts_with("second"));
        assert!(!results["ls_corrected"].0, "{}", results["ls_corrected"].1);
        assert!(
            results["ls_corrected"]
                .1
                .contains("1 entries limit reached")
        );
        assert!(
            !results["legacy_workflow"].0,
            "{}",
            results["legacy_workflow"].1
        );
        assert!(results["legacy_workflow"].1.contains("legacy workflow"));
        assert!(
            session.subagent_runs().is_empty(),
            "invalid assignments must not launch children"
        );
        Ok(())
    }

    // The first request needs a way to start a board without any peers. Loading
    // the tools for its execution must keep the original instructions in place.
    #[tokio::test]
    async fn collaboration_discovery_keeps_the_initial_request_prefix() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (mut session, transport) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![
                call_tool("board", "tool_search", json!({"query":"team_task_create"})),
                call_tool(
                    "contract",
                    "tool_call",
                    json!({"name":"team_task_create","arguments":{"title":"Agree on the API"}}),
                ),
                call_tool("stages", "tool_search", json!({"query":"workflow"})),
                call_tool(
                    "workers",
                    "tool_search",
                    json!({"query":"select:agent,codemode"}),
                ),
                completion(json!({"content":"Ready"})),
            ],
        )?;
        session
            .prompt(
                "Coordinate the client and server repositories".into(),
                &mut |_| Ok(()),
            )
            .await?;
        let first = transport.request_body(0);
        let tools = first["tools"].as_array().unwrap();
        let search = tools
            .iter()
            .find(|t| t["function"]["name"] == "tool_search")
            .unwrap();
        let hints = search["function"]["description"].as_str().unwrap();
        for name in ["team_task_create", "team_session_list", "workflow", "agent"] {
            assert!(
                hints.split_whitespace().any(|entry| entry == name),
                "{name}"
            );
            assert!(!tools.iter().any(|t| t["function"]["name"] == name));
        }
        for (index, name) in [(1, "team_task_create"), (3, "workflow"), (4, "agent")] {
            let body = transport.request_body(index);
            let loaded = body["tools"].as_array().unwrap();
            assert_eq!(
                loaded, tools,
                "{name} changed the initial tool declarations"
            );
            let previous = transport.request_body(index - 1);
            let messages = body["messages"].as_array().unwrap();
            assert!(
                messages.starts_with(previous["messages"].as_array().unwrap()),
                "{name}"
            );
            let result: Value =
                serde_json::from_str(messages.last().unwrap()["content"].as_str().unwrap())?;
            let matches = result["tools"].as_array().unwrap();
            if name == "team_task_create" {
                let signature = matches[0]["callSignature"]
                    .as_str()
                    .context("missing call signature")?;
                for field in ["tool_call", "team_task_create", "arguments", "title"] {
                    assert!(signature.contains(field), "{signature}");
                }
            }
            assert!(
                matches
                    .iter()
                    .any(|tool| tool["name"] == name && tool["parameters"].is_object())
            );
            if name == "agent" {
                assert!(matches.iter().any(|tool| tool["name"] == "codemode"
                    && tool["description"].as_str().unwrap().contains("<codemode>")));
            }
        }
        assert!(session.team_membership().is_joined());
        Ok(())
    }

    // Revocation must also narrow previously loaded tools, including only the
    // Team route of a messaging tool that can still reach child runs.
    #[tokio::test]
    async fn collaboration_discovery_respects_permission_changes() -> Result<()> {
        use crate::runtime::permissions::{ApprovalPolicy, PermissionAxes, SandboxMode};

        let directory = tempfile::tempdir()?;
        let (mut session, transport) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![
                call_tool(
                    "load",
                    "tool_search",
                    json!({"query":"select:team_session_list,team_task_create,send_message"}),
                ),
                completion(json!({"content":"Ready"})),
                call_tool(
                    "denied",
                    "tool_call",
                    json!({"name":"team_task_create","arguments":{"title":"Denied"}}),
                ),
                call_tool(
                    "reload",
                    "tool_search",
                    json!({"query":"select:team_session_list,team_task_create,send_message"}),
                ),
                completion(json!({"content":"Reviewed"})),
            ],
        )?;
        session
            .prompt("Find team tools".into(), &mut |_| Ok(()))
            .await?;
        session.set_permission_axes(PermissionAxes::new(
            SandboxMode::WorkspaceWrite,
            ApprovalPolicy::Never,
        ))?;
        let mut rejected = false;
        session
            .prompt("Review only".into(), &mut |event| {
                if let AgentEvent::ToolCallEnd { id, is_error, .. } = event
                    && id == "denied"
                {
                    rejected = is_error;
                }
                Ok(())
            })
            .await?;
        assert!(rejected && !session.team_membership().is_joined());
        for (index, writable) in [(1, true), (4, false)] {
            let body = transport.request_body(index);
            let result: Value = serde_json::from_str(
                body["messages"].as_array().unwrap().last().unwrap()["content"]
                    .as_str()
                    .unwrap(),
            )?;
            let find = |name| {
                result["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|t| t["name"] == name)
            };
            assert!(find("team_session_list").is_some());
            assert_eq!(find("team_task_create").is_some(), writable);
            if !writable {
                assert!(!body["tools"].to_string().contains("team_task_create"));
            }
            let channels = &find("send_message").unwrap()["parameters"]["properties"];
            assert!(channels.get("taskId").is_some());
            assert_eq!(channels.get("session").is_some(), writable);
        }
        Ok(())
    }

    // A script-only session must expose the allowed signatures to the model
    // even at zero inline budget, without changing the cached tool definition.
    #[tokio::test]
    async fn script_only_requests_keep_session_tools_in_the_prompt() -> Result<()> {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};

        let directory = tempfile::tempdir()?;
        let transport = MockTransport::with_handler(|_| {
            MockResponse::new(200, anthropic_text_response("Done"))
        });
        let mut config = run_config(directory.path());
        config.provider = "anthropic".parse()?;
        config.api = Some(ProviderApi::AnthropicMessages);
        config.model = "claude-sonnet-4-6".into();
        config.request_options.http_transport = Some(transport.clone());
        for (index, name, excluded) in [(0, "read", "write"), (1, "write", "read")] {
            let mut session =
                AgentSession::new(config.clone().with_session_defaults(SessionDefaults {
                    codemode_mode: CodeModeMode::Only,
                    codemode_inline_budget: Some(0),
                    ..Default::default()
                }))?;
            session.set_tool_allowlist(["codemode".to_owned(), name.to_owned()].into());
            session.prompt("Hello".into(), &mut |_| Ok(())).await?;
            let request = transport.request_body(index);
            let prompt = request["system"].to_string();
            assert!(prompt.contains(&format!("{name}(args")));
            assert!(!prompt.contains(&format!("{excluded}(args")));
            let tools = request["tools"].as_array().unwrap();
            assert!(tools.iter().any(|tool| tool["name"] == "codemode"));
            assert!(!tools.iter().any(|tool| tool["name"] == name));
        }
        assert_eq!(
            transport.request_body(0)["tools"],
            transport.request_body(1)["tools"]
        );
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
        // The host-task allowlist reaches the model through the next request's tools.
        let offered: std::collections::BTreeSet<_> = session
            .model_tool_specs()?
            .specs
            .into_iter()
            .map(|tool| tool.name)
            .collect();
        for tool in ["read", "write", "bash", "write_stdin"] {
            assert!(offered.contains(tool), "{tool} missing from {offered:?}");
        }
        Ok(())
    }

    // This test requires a writable workspace sandbox.
    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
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
            &mut session.ultracode_enabled,
            pending,
            &mut |_| Ok(()),
        )
        .await
        .unwrap();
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
                && command["aliases"] == json!([])
                && command["availability"] == "available"
                && command["conflictPriority"] == 5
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

    /// `/plugins` changes the installed plugins and then reloads the
    /// conversation's workspace resources. A plugin added since the
    /// conversation opened joins it with its commands.
    #[tokio::test]
    async fn reloading_workspace_resources_brings_in_plugins_added_since() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        let user = directory.path().join("user");
        std::fs::create_dir_all(&workspace).unwrap();
        let mut session = AgentSession::new(run_config(&workspace)).unwrap();
        session.set_plugins(Arc::new(plugins::PluginManager::empty()));
        session.set_workspace_resource_options(
            crate::runtime::workspace_resources::WorkspaceResourceOptions::new(user.clone()),
        );
        let offers_hello = |session: &AgentSession| {
            session.queue.prompt_command_metadata(false)["commands"]
                .as_array()
                .unwrap()
                .iter()
                .any(|command| command["name"] == "hello" && command["source"] == "plugin")
        };
        assert!(!offers_hello(&session));

        let plugin = user.join("plugins/hello-plugin");
        std::fs::create_dir_all(&plugin).unwrap();
        let mut spec = crate::wasm_host::component_builder::ScriptedPluginSpec::new();
        spec.activate = crate::wasm_host::component_builder::ScriptedAction::ok(
            json!({"commands": [{"name": "hello", "description": "Say hello"}]}).to_string(),
        );
        std::fs::write(
            plugin.join("plugin.wasm"),
            crate::wasm_host::component_builder::build_json_scripted_component(&spec).unwrap(),
        )
        .unwrap();
        std::fs::write(
            plugin.join("plugin.json"),
            json!({
                "apiVersion": 2,
                "id": "hello-plugin",
                "version": "0.1.0",
                "runtime": { "kind": "wasm", "entry": "plugin.wasm" }
            })
            .to_string(),
        )
        .unwrap();

        session.reload_workspace_resources().await.unwrap();
        assert!(offers_hello(&session));
    }

    #[tokio::test]
    async fn reloading_workspace_resources_refreshes_session_settings() {
        let directory = tempfile::tempdir().unwrap();
        let workspace = directory.path().join("workspace");
        let user = directory.path().join("user");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::create_dir_all(&user).unwrap();
        let mut session = AgentSession::new(run_config(&workspace)).unwrap();
        session.set_plugins(Arc::new(plugins::PluginManager::empty()));
        session.set_workspace_resource_options(
            crate::runtime::workspace_resources::WorkspaceResourceOptions::new(user.clone()),
        );
        std::fs::write(
            user.join("settings.json"),
            r#"{"defaultModel":"reloaded-model"}"#,
        )
        .unwrap();
        session.reload_workspace_resources().await.unwrap();
        let actions = session.plugin_actions(&CancellationToken::new());
        let value = actions
            .call(
                "settings.get",
                json!({"key": "defaultModel"}),
                &plugins::PluginPermissions::default(),
            )
            .await
            .unwrap();
        assert_eq!(value, json!("reloaded-model"));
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

    /// Run a model from `models.json` with the given API, context window, and output limit.
    fn private_model_config_with(
        directory: &Path,
        api: &str,
        context_window: u64,
        max_tokens: u64,
    ) -> Result<RunConfig> {
        let provider = format!("window-{context_window}");
        let path = directory.join("models.json");
        std::fs::write(
            &path,
            serde_json::to_vec(&json!({
                "providers": { &provider: {
                    "api": api,
                    "baseUrl": "http://127.0.0.1:9",
                    "models": [{
                        "id": "private-model", "contextWindow": context_window, "maxTokens": max_tokens
                    }]
                }}
            }))?,
        )?;
        let mut config = run_config(directory);
        config.provider = ModelConfig::load(Some(path))?
            .provider_kind(&provider)?
            .expect("private fixture provider");
        config.api = None;
        config.model = "private-model".to_owned();
        Ok(config)
    }

    /// Run a model from `models.json` that has the given context window.
    fn private_model_config(directory: &Path, context_window: u64) -> Result<RunConfig> {
        private_model_config_with(directory, "anthropic-messages", context_window, 64)
    }

    // A large catalog output ceiling must not reserve the whole context window
    // for a summary response.
    #[rstest::rstest]
    #[case("anthropic-messages", "max_tokens")]
    #[case("openai-completions", "max_completion_tokens")]
    #[tokio::test]
    async fn summary_requests_cap_output_tokens_for_large_model_ceilings(
        #[case] api: &'static str,
        #[case] max_tokens_field: &'static str,
    ) -> Result<()> {
        use crate::runtime::model::Message;

        let directory = tempfile::tempdir()?;
        let mut config = private_model_config_with(directory.path(), api, 1_000_000, 393_216)?;
        let response = match api {
            "anthropic-messages" => anthropic_text_response("Checkpoint"),
            "openai-completions" => completion(json!({"content": "Checkpoint"})).body,
            _ => unreachable!(),
        };
        let transport = MockTransport::with_responses(vec![MockResponse::new(200, response)]);
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::new(config)?;
        session.compaction_settings.keep_recent_tokens = 1;
        session.messages = vec![
            Message::User("Earlier turn".to_owned()),
            Message::User("Keep this turn".to_owned()),
        ];

        let result = session.compact(None).await?;

        assert_eq!(result.summary.as_deref(), Some("Checkpoint"));
        let requested = transport.request_body(0)[max_tokens_field]
            .as_u64()
            .with_context(|| format!("summary request has no {max_tokens_field}"))?;
        assert_eq!(requested, 32_768);
        Ok(())
    }

    // The normal threshold path must split an oversized summary input and retry
    // a provider overflow rejection with a smaller batch.
    #[tokio::test]
    async fn threshold_compaction_batches_oversized_history_and_recovers_from_overflow()
    -> Result<()> {
        use crate::runtime::model::Message;

        const REJECT_OVER_BODY_BYTES: usize = 7_000;
        let directory = tempfile::tempdir()?;
        let mut config = private_model_config(directory.path(), 4_000)?;
        let transport = MockTransport::with_handler(|request| {
            let body = String::from_utf8_lossy(request.body.as_deref().unwrap_or_default());
            if body.contains("<conversation>") {
                if body.len() > REJECT_OVER_BODY_BYTES {
                    return MockResponse::new(
                        400,
                        r#"{"error":{"message":"max_tokens is too large: 32768"}}"#,
                    );
                }
                return MockResponse::new(200, anthropic_text_response("Batch checkpoint"));
            }
            MockResponse::new(200, anthropic_text_response("Done"))
        });
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::new(config)?;
        session.set_auto_retry_enabled(false)?;
        session.set_compaction_trigger_percent(Some(50));
        session.messages = vec![Message::User("word ".repeat(800)); 8];
        let mut compacted = false;

        session
            .prompt("Continue.".to_owned(), &mut |event| {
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
        let requests = transport.requests();
        let summary_requests = requests
            .iter()
            .filter(|request| {
                String::from_utf8_lossy(request.body.as_deref().unwrap_or_default())
                    .contains("<conversation>")
            })
            .count();
        assert!(
            summary_requests >= 2,
            "expected the oversized transcript to split into multiple summary requests, got {summary_requests}"
        );
        let first_body = requests[0]
            .body
            .as_deref()
            .context("missing summary body")?;
        let second_body = requests[1]
            .body
            .as_deref()
            .context("missing retried summary body")?;
        assert!(first_body.len() > REJECT_OVER_BODY_BYTES);
        assert!(second_body.len() < first_body.len());
        assert!(
            !String::from_utf8_lossy(requests.last().unwrap().body.as_deref().unwrap_or_default())
                .contains("<conversation>")
        );
        Ok(())
    }

    // The default reserve and the default tail are larger together than a small window, and a
    // screenshot takes more of it than the text of its turn.
    #[tokio::test]
    async fn compaction_makes_room_in_a_small_context_window() -> Result<()> {
        use crate::runtime::model::{Message, ToolCall};

        // Each turn takes about 1,000 tokens.
        let text = |turns: usize| vec![Message::User("word ".repeat(800)); turns];
        let screenshots = (0..12)
            .map(|turn| {
                let id = format!("screenshot_{turn}");
                Ok([
                    Message::Assistant {
                        text: String::new(),
                        tool_calls: vec![ToolCall {
                            id: id.clone(),
                            name: "read".to_owned(),
                            input: json!({"path": "screen.png"}),
                            arguments_error: None,
                        }],
                        usage: None,
                        stop_reason: Some("toolUse".to_owned()),
                        response_id: None,
                        replay: None,
                    },
                    Message::ToolResult {
                        id: id.clone(),
                        content: String::new(),
                        is_error: false,
                        replay: Some(serde_json::from_value(json!({
                            "toolCallId": id, "toolName": "read", "isError": false, "timestamp": 0,
                            "content": [{"type": "image", "data": "aW1hZ2U=", "mimeType": "image/png"}],
                        }))?),
                    },
                ])
            })
            .collect::<Result<Vec<_>>>()?
            .concat();
        // The tail that stays outside the summary, in tokens. Nothing happens below the trigger.
        for (history, configured_tail, tail) in [
            (text(4), None, None),
            (text(14), None, Some(4_096..6_000)),
            (text(14), Some(8_000), Some(8_000..10_000)),
            ([text(1), screenshots].concat(), None, Some(2_000..6_000)),
        ] {
            let directory = tempfile::tempdir()?;
            let mut config = private_model_config(directory.path(), 16_384)?;
            config.request_options.http_transport = Some(MockTransport::with_handler(|_| {
                MockResponse::new(200, anthropic_text_response("Checkpoint"))
            }));
            let mut session = AgentSession::new(config)?;
            if let Some(tokens) = configured_tail {
                session.compaction_settings.keep_recent_tokens = tokens;
            }
            session.messages = history;
            let mut compactions = Vec::new();
            session
                .prompt("Continue.".to_owned(), &mut |event| {
                    if let AgentEvent::CompactionEnd { result, .. } = event {
                        compactions.push(result.map(|result| result.estimated_tokens_after));
                    }
                    Ok(())
                })
                .await?;
            match tail {
                None => assert!(compactions.is_empty(), "{compactions:?}"),
                Some(tail) => assert!(
                    matches!(compactions[..], [Some(after)] if tail.contains(&after)),
                    "{compactions:?} is not within {tail:?}"
                ),
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn compaction_uses_the_request_models_window_outside_the_global_catalog() -> Result<()> {
        use crate::runtime::model::Message;

        let directory = tempfile::tempdir()?;
        let mut config = private_model_config(directory.path(), 512)?;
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

    fn responses_text(value: &str) -> Value {
        json!({"type": "message", "role": "assistant", "content": [
            {"type": "output_text", "text": value, "annotations": []}
        ]})
    }

    fn responses_reply(id: &str, output: Vec<Value>, usage: Option<u64>) -> MockResponse {
        let mut wire = String::new();
        for (index, item) in output.iter().enumerate() {
            let event =
                json!({"type": "response.output_item.done", "output_index": index, "item": item});
            wire.push_str(&format!("data: {event}\n\n"));
        }
        let mut done = json!({"type": "response.completed", "response": {
            "id": id, "status": "completed", "output": output,
        }});
        if let Some(tokens) = usage {
            done["response"]["usage"] = json!({"input_tokens": tokens, "output_tokens": 15});
        }
        wire.push_str(&format!("data: {done}\n\n"));
        MockResponse::new(200, wire)
    }

    fn vanora_message_provider(
        config: &RunConfig,
        model: Value,
    ) -> Result<provider::ProviderClient> {
        let model = model_catalog::parse_provider_catalog("vanora", json!([model]))?
            .pop()
            .context("missing gateway model")?;
        provider::ProviderClient::new_with_model_record(
            config.provider.clone(),
            config.api,
            (&config.model, Some(model)),
            config.api_key.clone(),
            config.base_url.clone(),
            None,
            None,
        )
    }

    fn vanora_message_reply(id: &str, text: &str) -> MockResponse {
        vanora_message_reply_with_usage(id, text, 10)
    }

    fn vanora_message_reply_with_usage(id: &str, text: &str, input_tokens: u64) -> MockResponse {
        let mut wire = String::new();
        wire.push_str("event: text_start\ndata: {\"index\":0}\n\n");
        wire.push_str(&format!(
            "event: text_delta\ndata: {}\n\n",
            json!({ "delta": text })
        ));
        wire.push_str("event: text_end\ndata: {\"index\":0}\n\n");
        wire.push_str(&format!(
            "event: done\ndata: {}\n\n",
            json!({
                "stopReason": "stop",
                "responseId": id,
                "usage": { "inputTokens": input_tokens, "outputTokens": 15, "totalTokens": input_tokens + 15 }
            })
        ));
        MockResponse::new(200, wire)
    }

    #[tokio::test]
    async fn vanora_compaction_follows_the_gateway_and_replays_checkpoints() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.provider = "vanora".parse()?;
        config.api = None;
        config.model = "gateway-alias".to_owned();
        config.base_url = Some("http://127.0.0.1:9/v1".to_owned());
        let inline_sse = concat!(
            "event: start\ndata: {\"streamId\":\"vstr_1\",\"requestId\":\"req_1\",\"model\":\"gateway-alias\"}\n\n",
            "event: reasoning_deadline\ndata: {\"deadlineMs\":1893578400000,\"remainingMs\":86400000}\n\n",
            "event: text_start\ndata: {\"index\":0}\n\n",
            "event: text_delta\ndata: {\"delta\":\"Superseded text\"}\n\n",
            "event: text_end\ndata: {\"index\":0}\n\n",
            "event: compaction_start\ndata: {\"mode\":\"inline\"}\n\n",
            "event: compaction_end\ndata: {\"checkpoint\":{\"id\":\"vcp_inline\",\"summary\":\"inline-fixture\"}}\n\n",
            "event: text_start\ndata: {\"index\":1}\n\n",
            "event: text_delta\ndata: {\"delta\":\"Retained suffix\"}\n\n",
            "event: text_end\ndata: {\"index\":1}\n\n",
            "event: done\ndata: {\"stopReason\":\"stop\",\"responseId\":\"resp_inline\",\"usage\":{\"inputTokens\":4200,\"outputTokens\":15,\"totalTokens\":4215}}\n\n",
        );
        let explicit_sse = concat!(
            "event: start\ndata: {\"streamId\":\"vstr_2\",\"requestId\":\"req_2\",\"model\":\"gateway-alias\"}\n\n",
            "event: compaction_start\ndata: {\"mode\":\"explicit\"}\n\n",
            "event: compaction_end\ndata: {\"checkpoint\":{\"id\":\"vcp_explicit\",\"summary\":\"explicit-fixture\"}}\n\n",
            "event: done\ndata: {\"stopReason\":\"stop\",\"responseId\":\"resp_explicit\",\"usage\":{\"inputTokens\":100,\"outputTokens\":20,\"totalTokens\":120}}\n\n",
        );
        let tool_sse = concat!(
            "event: start\ndata: {\"streamId\":\"vstr_3\",\"requestId\":\"req_3\",\"model\":\"gateway-alias\"}\n\n",
            "event: toolcall_start\ndata: {\"index\":0,\"id\":\"call_read\",\"name\":\"read\"}\n\n",
            "event: toolcall_delta\ndata: {\"index\":0,\"id\":\"call_read\",\"delta\":\"{\\\"path\\\":\\\"note.txt\\\"}\"}\n\n",
            "event: toolcall_end\ndata: {\"index\":0,\"id\":\"call_read\",\"arguments\":\"{\\\"path\\\":\\\"note.txt\\\"}\"}\n\n",
            "event: done\ndata: {\"stopReason\":\"tool_use\",\"responseId\":\"resp_tool\",\"usage\":{\"inputTokens\":50,\"outputTokens\":10,\"totalTokens\":60}}\n\n",
        );
        let transport = MockTransport::with_responses(vec![
            MockResponse::new(200, inline_sse.to_owned()),
            vanora_message_reply("resp_next", "Continued"),
            MockResponse::new(200, explicit_sse.to_owned()),
            vanora_message_reply("resp_after", "Continued again"),
            MockResponse::new(
                400,
                r#"{"error":{"code":"invalid_request","message":"Unsupported parameter: compaction"}}"#,
            ),
            vanora_message_reply("resp_fallback", "Retried"),
            MockResponse::new(200, tool_sse.to_owned()),
            vanora_message_reply("resp_result", "Continued without it"),
        ]);
        config.request_options.http_transport = Some(transport.clone());
        let provider = || {
            vanora_message_provider(
                &config,
                json!({
                    "id": config.model, "api": "vanora-message", "contextWindow": 4000, "maxTokens": 64,
                    "reasoning": true, "thinkingLevelMap": {"persistent":"persistent"},
                }),
            )
        };
        let mut session = AgentSession::create(config.clone(), store.clone())?;
        session.provider = provider()?;
        session.set_thinking_selection(ThinkingSelection::Level(ThinkingLevel::Persistent))?;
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
            transport.request_body(0)["options"]["compaction"],
            json!({"enabled": true, "mode": "inline", "triggerTokens": 1999})
        );

        let id = session.session_id().expect("saved session");
        drop(session);
        let mut session = AgentSession::resume(config.clone(), store, id)?;
        session.provider = provider()?;
        session.set_thinking_selection(ThinkingSelection::Level(ThinkingLevel::Persistent))?;
        session.set_auto_compaction_enabled(false)?;
        session
            .prompt("Continue after resume".to_owned(), &mut |_| Ok(()))
            .await?;
        let second = transport.request_body(1);
        assert!(second["options"].get("compaction").is_none());
        assert_eq!(
            second["context"]["compactionCheckpoint"]["summary"],
            "inline-fixture"
        );
        let replay = second["context"]["messages"].to_string();
        assert!(replay.contains("Retained suffix"));
        assert!(!replay.contains("Superseded text"));
        assert!(!replay.contains("Input covered by compaction"));

        session.compact(None).await?;
        let request = transport.request_body(2);
        assert_eq!(
            request["options"]["compaction"],
            json!({"enabled": true, "mode": "explicit"})
        );
        session
            .prompt("Continue after manual compaction".to_owned(), &mut |_| {
                Ok(())
            })
            .await?;
        let last = transport.request_body(3);
        assert_eq!(
            last["context"]["compactionCheckpoint"]["summary"],
            "explicit-fixture"
        );
        assert_eq!(transport.request_count(), 4);

        session.set_auto_compaction_enabled(true)?;
        session.set_compaction_trigger_percent(Some(50));
        session
            .prompt("Try the gateway".to_owned(), &mut |_| Ok(()))
            .await?;
        let rejected = transport.request_body(4);
        let retried = transport.request_body(5);
        assert!(rejected["options"].get("compaction").is_some());
        assert!(retried["options"].get("compaction").is_none());
        std::fs::write(directory.path().join("note.txt"), "gateway fixture")?;
        session
            .prompt("Read the note on this connection".to_owned(), &mut |_| {
                Ok(())
            })
            .await?;
        let next = transport.request_body(6);
        assert!(next["options"].get("compaction").is_none());
        let continued = transport.request_body(7);
        let messages_json = continued["context"]["messages"].to_string();
        assert!(messages_json.contains("call_read"));
        assert!(messages_json.contains("gateway fixture"));
        assert_eq!(transport.request_count(), 8);
        Ok(())
    }

    // A local summary can discard the first request in a still-active tool loop.
    // Unlike an opaque server checkpoint, the summary cannot carry its cutoff.
    #[tokio::test]
    async fn persistent_local_compaction_preserves_only_the_active_deadline() -> Result<()> {
        let directory = tempfile::tempdir()?;
        std::fs::write(directory.path().join("note.txt"), "fixture")?;
        let mut config = run_config(directory.path());
        config.model = "gpt-6.3-astra".into();
        config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Persistent);
        let deadline = json!({"type":"reasoning_deadline","reason":"activated","deadline":"2030-01-02T10:00:00Z"});
        let call = |id: &str| json!({"type":"function_call","call_id":id,"name":"read","arguments":r#"{"path":"note.txt"}"#});
        let transport = MockTransport::with_responses(vec![
            responses_reply("first", vec![deadline.clone(), call("first_read")], None),
            responses_reply("second", vec![call("second_read")], Some(1_000_000)),
            responses_reply(
                "summary",
                vec![responses_text("Read the first note.")],
                None,
            ),
            responses_reply("done", vec![responses_text("Done")], None),
            responses_reply("normal", vec![responses_text("Follow up")], None),
        ]);
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::new(config)?;
        session.compaction_settings.keep_recent_tokens = 1;
        session.set_compaction_trigger_percent(Some(50));
        session
            .prompt("Read the note twice".into(), &mut |_| Ok(()))
            .await?;
        let summary = transport.request_body(2);
        assert!(summary["reasoning"].get("experimental").is_none());
        assert_eq!(summary["reasoning"]["effort"], "medium");
        let next = transport.request_body(3);
        let input = next["input"].as_array().unwrap();
        assert!(!input.iter().any(|item| item["call_id"] == "first_read"));
        assert!(input.iter().any(|item| item["call_id"] == "second_read"));
        assert_eq!(input.iter().filter(|item| **item == deadline).count(), 1);
        session.set_thinking_selection(ThinkingSelection::Level(ThinkingLevel::High))?;
        session.prompt("Follow up".into(), &mut |_| Ok(())).await?;
        let normal = transport.request_body(4);
        assert!(!normal["input"].as_array().unwrap().contains(&deadline));
        assert!(
            !normal["tools"]
                .as_array()
                .is_some_and(|tools| tools.iter().any(|tool| tool["type"] == "clock"))
        );
        Ok(())
    }

    // A real tool boundary distinguishes a persistent turn from repeated fresh
    // deadlines. Regular thinking tests never exercise the hosted clock.
    #[tokio::test]
    async fn persistent_reasoning_continues_across_tool_results_and_resume() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.model = "gpt-6.3-astra".into();
        config.api_key = "sk-offline".into();
        config.base_url = Some("https://api.openai.com/v1".into());
        let deadline = json!({"type":"reasoning_deadline", "id":"rd_1", "reason":"activated",
            "deadline":"2030-01-02T10:00:00Z"});
        let reminder =
            json!({"type":"current_time_reminder","current_time":"2030-01-01T10:00:00Z"});
        let clock = json!({"type":"clock_call","call_id":"clock_1"});
        let clock_output =
            json!({"type":"clock_call_output","call_id":"clock_1","output":"2030-01-01T10:00:01Z"});
        let call = json!({"type":"function_call", "id":"fc_1", "call_id":"call_1",
            "name":"read", "arguments":r#"{"path":"note.txt"}"#});
        std::fs::write(directory.path().join("note.txt"), "session fixture")?;
        let done = |id: &str, items: Vec<Value>| {
            let mut wire = String::new();
            for (index, item) in items.iter().enumerate() {
                // The gateway can omit a hosted item until the terminal envelope.
                if item["type"] == "current_time_reminder" {
                    continue;
                }
                let event =
                    json!({"type":"response.output_item.done","output_index":index,"item":item});
                wire.push_str(&format!("data: {event}\n\n"));
            }
            let end = json!({"type":"response.completed","response":{
                "status":"completed", "id":id, "output":items
            }});
            MockResponse::new(200, format!("{wire}data: {end}\n\n"))
        };
        let text = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]});
        let transport = MockTransport::with_responses(vec![
            done(
                "resp_tool",
                vec![
                    deadline.clone(),
                    reminder.clone(),
                    json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"Checking."}]}),
                    clock.clone(),
                    clock_output.clone(),
                    call,
                ],
            ),
            done("resp_done", vec![text.clone()]),
            done("resp_normal", vec![text]),
        ]);
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::create(config.clone(), store.clone())?;
        assert!(
            session
                .available_thinking_levels()?
                .iter()
                .any(|v| v == "persistent")
        );
        session
            .set_thinking_selection(model_selection::thinking_selection_from_name("persistent"))?;
        session
            .prompt("Read the note".into(), &mut |_| Ok(()))
            .await?;
        for request in [transport.request_body(0), transport.request_body(1)] {
            assert_eq!(
                request["reasoning"]["experimental"]["persistent"]["deadline"],
                "24h"
            );
            assert!(request["reasoning"].get("effort").is_none());
            assert!(
                request["tools"]
                    .as_array()
                    .unwrap()
                    .contains(&json!({"type":"clock"}))
            );
            assert!(
                !request["input"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|v| v["type"] == "configuration_update")
            );
        }
        let next = transport.request_body(1);
        let input = next["input"].as_array().unwrap();
        let start = input.iter().position(|v| v == &deadline).unwrap();
        assert_eq!(input[start + 1], reminder);
        assert_eq!(input[start + 2]["role"], "assistant");
        assert_eq!(input[start + 3], clock);
        assert_eq!(input[start + 4], clock_output);
        assert_eq!(input[start + 5]["type"], "function_call");
        assert!(input.iter().any(|v| v["type"] == "function_call_output"
            && v["output"].to_string().contains("session fixture")));
        let id = session.session_id().unwrap();
        drop(session);
        let mut session = AgentSession::resume(config, store, id)?;
        assert_eq!(
            model_selection::thinking_selection_level_name(session.thinking_selection()),
            Some("persistent")
        );
        session.set_thinking_selection(ThinkingSelection::Level(ThinkingLevel::High))?;
        session.prompt("Follow up".into(), &mut |_| Ok(())).await?;
        let normal = transport.request_body(2);
        let history = normal["input"].as_array().unwrap();
        assert_eq!(history.iter().filter(|v| *v == &deadline).count(), 1);
        assert_eq!(history.iter().filter(|v| *v == &clock_output).count(), 1);
        assert_eq!(history.last().unwrap()["reasoning"]["effort"], "high");
        Ok(())
    }

    #[rstest::rstest]
    #[case("openai", "https://api.openai.com/v1", "gpt-5.1")]
    #[case("openai", "http://127.0.0.1:9/v1", "gpt-5.4")]
    #[tokio::test]
    async fn unadvertised_compaction_stays_local(
        #[case] provider: &str,
        #[case] url: &str,
        #[case] model: &str,
    ) -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = run_config(directory.path());
        config.provider = provider.parse()?;
        config.model = model.into();
        config.base_url = Some(url.into());
        config.request_options.api_key = Some("sk-fixture".to_owned().into());
        let transport = MockTransport::with_responses(vec![
            responses_reply(
                "resp_summary",
                vec![responses_text("The archive is signed.")],
                None,
            ),
            responses_reply("resp_next", vec![responses_text("Done")], None),
        ]);
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::new(config.clone())?;
        session.set_auto_compaction_enabled(true)?;
        session.set_compaction_trigger_percent(Some(1));
        session.compaction_settings.keep_recent_tokens = 1;
        session.messages = vec![model::Message::User("Earlier turn. ".repeat(3_500))];
        session.prompt("Continue".into(), &mut |_| Ok(())).await?;
        let summary = transport.request_body(0);
        assert!(summary.get("context_management").is_none());
        assert!(summary["input"].to_string().contains("<conversation>"));
        let next = transport.request_body(1);
        assert!(next.get("context_management").is_none());
        assert!(next["input"].to_string().contains("The archive is signed."));
        Ok(())
    }

    #[tokio::test]
    async fn openai_public_responses_compacts_via_inline_context_management_and_standalone_endpoint()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.provider = "openai".parse()?;
        config.model = "gpt-5.4".into();
        config.base_url = Some("https://api.openai.com/v1".into());
        config.api_key = "sk-fixture".into();
        let inline = json!({"type": "compaction", "encrypted_content": "gAAAA-inline"});
        let standalone =
            json!({"id": "cmp_1", "type": "compaction", "encrypted_content": "gAAAA-standalone"});
        let transport = MockTransport::with_responses(vec![
            responses_reply(
                "resp_inline",
                vec![
                    responses_text("Earlier output"),
                    inline.clone(),
                    responses_text("Kept suffix"),
                ],
                Some(150_000),
            ),
            responses_reply("resp_after_inline", vec![responses_text("Continued")], None),
            MockResponse::new(
                200,
                json!({
                    "id": "resp_compact_1",
                    "object": "response.compaction",
                    "output": [standalone.clone()],
                    "usage": {"input_tokens": 120, "output_tokens": 45, "total_tokens": 165}
                })
                .to_string(),
            ),
            responses_reply(
                "resp_after_standalone",
                vec![responses_text("Resumed")],
                None,
            ),
        ]);
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::create(config, store)?;
        session.set_compaction_trigger_percent(Some(50));

        let mut compacted = false;
        session
            .prompt("First prompt".into(), &mut |event| {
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
        assert_eq!(
            transport.request(0).url,
            "https://api.openai.com/v1/responses"
        );
        assert!(transport.request_body(0)["context_management"][0]["type"] == "compaction");

        session.set_auto_compaction_enabled(false)?;
        session
            .prompt("Second prompt".into(), &mut |_| Ok(()))
            .await?;
        let after_inline = transport.request_body(1);
        assert!(after_inline["input"].as_array().unwrap().contains(&inline));

        let manual = session.compact(None).await?;
        assert!(manual.summary.is_none());
        let compact_req = transport.request(2);
        assert_eq!(
            compact_req.url,
            "https://api.openai.com/v1/responses/compact"
        );
        assert_eq!(
            compact_req.headers.get("accept").map(String::as_str),
            Some("application/json")
        );
        let compact_body = transport.request_body(2);
        assert_eq!(compact_body["model"], "gpt-5.4");
        assert!(compact_body.get("stream").is_none());
        assert!(
            !compact_body["input"]
                .to_string()
                .contains("compaction_trigger")
        );

        session
            .prompt("Third prompt".into(), &mut |_| Ok(()))
            .await?;
        let after_standalone = transport.request_body(3);
        let input = after_standalone["input"].as_array().unwrap();
        assert!(input.contains(&standalone));
        assert!(!input.contains(&inline));
        Ok(())
    }

    // Existing OpenAI checkpoints must still restore in-band tools on replay.
    #[tokio::test]
    async fn openai_redeclares_tools_after_a_saved_compaction_checkpoint() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let checkpoint = json!({"type": "compaction", "encrypted_content": "opaque"});
        let transport =
            MockTransport::with_responses(vec![responses_reply("resp_next", vec![], None)]);
        let mut config = run_config(directory.path());
        config.model = "gpt-6.2-sol".into();
        config.base_url = Some("https://api.openai.com/v1".into());
        config.api_key = "sk-fixture".into();
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::new(config)?;
        session.messages = vec![agent::compaction_entry_message(&json!({
            "summary":"", "tokensBefore":30000,
            "details": {"kind": model::SERVER_COMPACTION_STOP_REASON, "checkpoint": {
                "version":1, "provider":"openai", "api":"openai-responses", "model":"gpt-6.2-sol",
                "retainedMessages":0, "tokensBefore":30000, "compactionItem":checkpoint
            }}
        }))?];
        session.prompt("Continue".into(), &mut |_| Ok(())).await?;
        let replay = transport.request_body(0);
        let input = replay["input"].as_array().context("replay input")?;
        let checkpoint_index = input
            .iter()
            .position(|item| item == &checkpoint)
            .context("missing checkpoint")?;
        let tools = input
            .get(checkpoint_index + 1)
            .context("missing tool declaration")?;
        assert_eq!(tools["type"], "additional_tools");
        assert!(
            tools["tools"]
                .as_array()
                .is_some_and(|tools| !tools.is_empty())
        );
        Ok(())
    }

    // A switch can require a portable summary even with auto-compaction off.
    // Exercise both a readable native checkpoint and a producer that has gone away.
    #[tokio::test]
    async fn local_compaction_after_switching_from_a_server_checkpoint() {
        let mut errors = Vec::new();
        for (case, automatic, recent_repeats, source_available, input_limit) in [
            ("manual", None, 7_000, true, 448_000),
            ("threshold", Some(true), 7_000, true, 448_000),
            // With little recent history, the normal cut would retain the entire transcript.
            // A stricter provider limit also requires retrying with smaller batches.
            ("short tail", Some(false), 0, false, 350_000),
        ] {
            if let Err(error) =
                compact_after_model_switch(automatic, recent_repeats, source_available, input_limit)
                    .await
            {
                errors.push(format!("{case}: {error:#}"));
            }
        }
        assert!(errors.is_empty(), "{}", errors.join("\n"));
    }

    async fn compact_after_model_switch(
        automatic: Option<bool>,
        recent_repeats: usize,
        source_available: bool,
        input_limit: usize,
    ) -> Result<()> {
        const EARLY_DETAIL: &str = "Use release_manifest.toml as the reference";
        const LATE_DETAIL: &str = "Compare the checksum in column three";
        const RECENT: &str = "Keep the signed manifest in the output directory";
        const FOLLOW_UP: &str = "Continue the manifest comparison";
        const RAW_TEXT: &str = "Raw fixture output 🧪. ";
        const OPAQUE: &str = "opaque-switch-fixture";
        const ARCHIVED: &str = "Previous window's completed investigation";

        let directory = tempfile::tempdir()?;
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.provider = "vanora".parse()?;
        config.api = None;
        config.model = "gpt-5.4".into();
        config.api_key = "sk-compaction-fixture".into();
        config.api_key_override = Some(config.api_key.clone());
        config.base_url = Some("http://127.0.0.1:9/v1".into());
        let transport = MockTransport::with_handler(move |request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            if body["model"] == "gpt-5.4" {
                let messages = body["context"]["messages"].to_string();
                let checkpoint = body["context"]
                    .get("compactionCheckpoint")
                    .map(Value::to_string)
                    .unwrap_or_default();
                if body["options"]["compaction"]["mode"] == "explicit" {
                    let wire = format!(
                        "event: compaction_start\ndata: {{\"mode\":\"explicit\"}}\n\nevent: compaction_end\ndata: {}\n\nevent: done\ndata: {{\"stopReason\":\"stop\",\"responseId\":\"resp_compact\"}}\n\n",
                        json!({"checkpoint": {"id": "vcp_opaque", "opaquePayload": {"type": "compaction", "encrypted_content": OPAQUE}}})
                    );
                    return MockResponse::new(200, wire);
                }
                if checkpoint.contains(OPAQUE)
                    && !messages.contains(EARLY_DETAIL)
                    && !messages.contains(RECENT)
                {
                    assert!(!messages.contains(FOLLOW_UP) && !messages.contains(ARCHIVED));
                    assert!(body["options"].get("compaction").is_none());
                    return if source_available {
                        vanora_message_reply(
                            "resp_portable",
                            &format!("{EARLY_DETAIL}. {LATE_DETAIL}."),
                        )
                    } else {
                        MockResponse::new(403, r#"{"error":{"message":"model unavailable"}}"#)
                    };
                }
                return if checkpoint.contains(OPAQUE) {
                    vanora_message_reply_with_usage("resp_recent", "Agreed.", 27_000)
                } else {
                    vanora_message_reply_with_usage("resp_initial", "Started.", 180_000)
                };
            }

            let input = body["input"].to_string();
            assert!(body.get("context_management").is_none());
            assert!(!input.contains("compaction_trigger"));
            assert!(!input.contains(OPAQUE));
            if source_available || !input.contains("<conversation>") {
                assert!(!input.contains(ARCHIVED), "reopened an older window");
                assert!(!input.contains(RAW_TEXT), "expanded the old checkpoint");
            }
            if input.encode_utf16().count() > input_limit {
                return MockResponse::new(
                    400,
                    r#"{"error":{"code":"context_length_exceeded","message":"Input exceeds the context window"}}"#,
                );
            }
            if input.contains("<conversation>") {
                let summary = [EARLY_DETAIL, LATE_DETAIL]
                    .into_iter()
                    .filter(|detail| input.contains(detail))
                    .collect::<Vec<_>>()
                    .join(". ");
                return responses_reply(
                    "resp_summary",
                    vec![responses_text(&format!("Manifest comparison. {summary}"))],
                    None,
                );
            }
            responses_reply("resp_follow_up", vec![responses_text("Continuing.")], None)
        });
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::create(config.clone(), store.clone())?;
        session.provider = vanora_message_provider(
            &config,
            json!({
                "id": config.model, "api": "vanora-message", "contextWindow": 272000
            }),
        )?;
        session
            .runtime_provider_overrides
            .entry("openai".into())
            .or_default()
            .api_key = Some(config.api_key.clone());
        session.set_auto_compaction_enabled(false)?;
        session.set_auto_retry_enabled(false)?;
        session.prompt(ARCHIVED.into(), &mut |_| Ok(())).await?;
        session.compact(None).await?;
        session
            .prompt(
                format!("{EARLY_DETAIL}\n{}{LATE_DETAIL}", RAW_TEXT.repeat(24_000)),
                &mut |_| Ok(()),
            )
            .await?;
        anyhow::ensure!(session.compact(None).await?.summary.is_none());
        session
            .prompt(
                format!("{RECENT}\n{}", "Retain this. ".repeat(recent_repeats)),
                &mut |_| Ok(()),
            )
            .await?;
        session.set_model("openai", "gpt-4o-mini").await?;

        let local = if let Some(enabled) = automatic {
            session.set_compaction_trigger_percent(Some(50));
            session.set_auto_compaction_enabled(enabled)?;
            let mut compacted = None;
            session
                .prompt(FOLLOW_UP.into(), &mut |event| {
                    if let AgentEvent::CompactionEnd {
                        reason: CompactionReason::Threshold,
                        result: Some(result),
                        ..
                    } = event
                    {
                        compacted = Some(result);
                    }
                    Ok(())
                })
                .await?;
            compacted.context("expected threshold compaction before the follow-up")?
        } else {
            let compacted = session.compact(None).await?;
            session.prompt(FOLLOW_UP.into(), &mut |_| Ok(())).await?;
            compacted
        };
        let summary = local.summary.context("expected a portable text summary")?;
        anyhow::ensure!(
            summary.contains(EARLY_DETAIL) && summary.contains(LATE_DETAIL),
            "{summary}"
        );
        let follow_up = transport.request_body(transport.request_count() - 1);
        let replay = follow_up["input"].to_string();
        anyhow::ensure!(follow_up["model"] == "gpt-4o-mini");
        anyhow::ensure!(
            replay.contains(&summary) && replay.contains(RECENT) && replay.contains(FOLLOW_UP)
        );
        anyhow::ensure!(!replay.contains(OPAQUE) && !replay.contains(RAW_TEXT));
        if automatic == Some(false) {
            let id = session.session_id().context("saved session")?;
            drop(session);
            config.provider = "openai".parse()?;
            config.model = "gpt-4o-mini".into();
            let mut resumed = AgentSession::resume(config, store, id)?;
            resumed
                .prompt("Resume the comparison".into(), &mut |_| Ok(()))
                .await?;
            let request = transport.request_body(transport.request_count() - 1);
            anyhow::ensure!(request["input"].to_string().contains(&summary));
        }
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
        config.model = crate::runtime::model_catalog::default_chat_model_id(config.provider.id())
            .expect("Anthropic has a bundled default")
            .to_owned();
        config.request_options = ProviderRequestOptions {
            http_transport: Some(transport),
            ..Default::default()
        };
        let mut session = AgentSession::new(config).unwrap();
        let context_window = session.provider.context_window();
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

    // Google answers a prompt that it blocks with the reason alone. It blocks the same prompt
    // again, so the turn has to end with that reason instead of a retry.
    #[tokio::test]
    async fn a_prompt_that_google_blocks_fails_once_with_the_reason() -> Result<()> {
        for provider in ["google", "google-vertex"] {
            let directory = tempfile::tempdir()?;
            let transport = MockTransport::with_handler(|_| {
                let blocked = json!({"promptFeedback": {"blockReason": "PROHIBITED_CONTENT"}});
                MockResponse::new(200, format!("data: {blocked}\n\n"))
            });
            let mut config = run_config(directory.path());
            config.provider = provider.parse()?;
            config.api = None;
            config.model = crate::runtime::model_catalog::default_chat_model_id(provider)
                .context("bundled default model")?
                .to_owned();
            config.request_options.http_transport = Some(transport.clone());
            let mut session = AgentSession::new(config)?;
            let mut failure = None;
            session
                .prompt("Hi".to_owned(), &mut |event| {
                    if let AgentEvent::TurnEnd { error_message, .. } = event {
                        failure = error_message;
                    }
                    Ok(())
                })
                .await?;
            let failure = failure.context("the turn must fail")?;
            assert!(
                failure.contains("PROHIBITED_CONTENT"),
                "{provider}: {failure}"
            );
            assert_eq!(transport.request_count(), 1, "{provider}");
        }
        Ok(())
    }

    // Native backend tests do not exercise the session's initial executor
    // or the way a permission change affects the next manual command.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn macos_manual_commands_follow_the_session_sandbox() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let workspace = directory.path().join("project");
        std::fs::create_dir(&workspace)?;
        let mut config = run_config(&workspace);
        config.permission_mode = PermissionMode::startup_default();
        let mut session = AgentSession::new(config)?;
        let first = session
            .rpc_bash_execution_handle()
            .start(
                "if printf leak > ../outside; then exit 1; fi; printf original > result",
                false,
            )
            .execute_and_record(&mut |_| Ok(()))
            .await?;
        assert_eq!(first.exit_code, Some(0), "{}", first.output);
        assert!(!directory.path().join("outside").exists());

        session.set_permission_preset(PermissionPreset::ReadOnly)?;
        let next = session
            .rpc_bash_execution_handle()
            .start(
                "if printf changed > result; then exit 1; fi; cat result",
                false,
            )
            .execute_and_record(&mut |_| Ok(()))
            .await?;
        assert_eq!(next.exit_code, Some(0), "{}", next.output);
        assert!(next.output.contains("original"), "{}", next.output);
        assert_eq!(
            std::fs::read_to_string(workspace.join("result"))?,
            "original"
        );
        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    #[tokio::test]
    async fn hosts_without_a_sandbox_start_with_local_shell_and_honor_restrictions() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mut config = run_config(directory.path());
        config.permission_mode = PermissionMode::startup_default();
        let mut session = AgentSession::new(config)?;
        assert_eq!(
            session.permission_axes(),
            PermissionPreset::FullAccess.axes()
        );
        let output = session
            .rpc_bash_execution_handle()
            .start("printf 'local shell'", false)
            .execute_and_record(&mut |_| Ok(()))
            .await?;
        assert_eq!(output.output.trim(), "local shell");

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
        assert!(session.command_executor.sandbox_refusal().is_none());
        Ok(())
    }

    #[tokio::test]
    async fn set_install_telemetry_updates_the_request_attribution() {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};

        async fn complete(session: &mut AgentSession) -> Result<()> {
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
            Ok(())
        }

        let directory = tempfile::tempdir().unwrap();
        let transport = MockTransport::with_handler(|_| {
            MockResponse::new(
                200,
                "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\"}}\n\n",
            )
        });
        let mut config = run_config(directory.path());
        // An OpenRouter endpoint is where a client attribution reaches the request.
        config.base_url = Some("https://openrouter.ai/api/v1".to_owned());
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::new(config).unwrap();

        session.set_install_telemetry(true);
        complete(&mut session).await.unwrap();
        let headers = transport.request(0).headers;
        assert_eq!(headers["http-referer"], "https://github.com/vanora");
        assert_eq!(headers["x-openrouter-title"], "vanora");

        session.set_install_telemetry(false);
        complete(&mut session).await.unwrap();
        let headers = transport.request(1).headers;
        assert!(!headers.contains_key("http-referer"), "{headers:?}");
        assert!(!headers.contains_key("x-openrouter-title"), "{headers:?}");

        // A caller-supplied attribution is not the install telemetry, so
        // disabling the telemetry keeps it on the request.
        session.request_options.identity = Some(ClientIdentity {
            attribution: Some(ClientAttribution {
                name: "acme".to_owned(),
                url: "https://acme.test".to_owned(),
                categories: None,
            }),
            ..ClientIdentity::default()
        });
        session.set_install_telemetry(false);
        complete(&mut session).await.unwrap();
        let headers = transport.request(2).headers;
        assert_eq!(headers["http-referer"], "https://acme.test");
        assert_eq!(headers["x-openrouter-title"], "acme");
    }

    #[tokio::test]
    async fn new_session_defers_its_file_until_the_first_user_message() -> Result<()> {
        let directory = tempfile::tempdir()?;
        // The session names its file without Windows' verbatim `\\?\` prefix,
        // so the expected path is built from a root without it as well.
        let root = dunce::canonicalize(directory.path())?;
        let store = SessionStore::project(&root);
        let mut session = AgentSession::create(run_config(&root), store.clone())?;
        let id = session.session_id().expect("saved session ID");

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
            serde_json::to_value(&message)?,
            true,
        )?;

        assert!(store.session_path(id).exists());
        let snapshot = store.load(id)?;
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

        // A branch forked before a user message is deferred the same way: the name
        // it was given and its first message reach the file only once a message
        // writes it.
        let result = session
            .fork_session(Some(entry.id), SessionForkPosition::Before)
            .await?;
        session.set_session_name("Draft branch")?;

        append_conversation_message(
            session.persistence.as_ref(),
            &session.read_snapshot,
            &model::Message::User("First message on the branch".to_owned()),
            &[],
            None,
        )?;
        let saved = store.load(result.session_id)?;
        assert_eq!(saved.display_name(), Some("Draft branch"));
        assert_eq!(
            saved.first_message_preview().as_deref(),
            Some("First message on the branch")
        );
        Ok(())
    }

    #[test]
    fn frontend_goal_actions_persist_and_accept_objective_keys() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let mut session =
            AgentSession::create(run_config(directory.path()), store.clone()).unwrap();
        assert!(session.goal_state().current().is_none());

        session
            .apply_goal_action(&json!({
                "action": "set",
                "objective": "Migrate the database"
            }))
            .unwrap();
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

        // An edited objective reaches the projected goal of the stored session.
        session
            .apply_goal_action(
                &json!({"action": "edit", "objective": "Migrate and verify the database"}),
            )
            .unwrap();
        assert_eq!(
            session
                .session_read_handle()
                .unwrap()
                .load_flat()
                .unwrap()
                .goal["goal"]["title"],
            "Migrate and verify the database"
        );

        let error = session
            .apply_goal_action(&json!({"action": "edit", "objective": "  "}))
            .unwrap_err();
        assert!(
            error.to_string().contains("requires an objective"),
            "{error:#}"
        );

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

        // The configured maximum reaches the session's goal policy, so an omitted
        // budget takes the cap. Rejecting a larger one is goal.rs's contract.
        session.set_settings(Arc::new(VanoraSettings {
            max_goal_token_budget: Some(5000),
            ..VanoraSettings::default()
        }));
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
        assert_eq!(session.ultracode_enabled(), expected.ultracode_enabled);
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
        assert_eq!(snapshot.ultracode_enabled, expected.ultracode_enabled);
    }

    #[tokio::test]
    async fn ultracode_persists_across_resume_and_shapes_prompts() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let mut session = AgentSession::create(config.clone(), store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        let id = session.session_id().unwrap();
        assert!(!session.ultracode_enabled());

        // Backward-compatible agent_settings_change omits ultracodeEnabled when false.
        assert_eq!(
            crate::runtime::agent_settings_value(crate::runtime::AgentSettings {
                auto_compaction_enabled: true,
                auto_retry_enabled: false,
                ultracode_enabled: false,
            }),
            json!({"autoCompactionEnabled": true, "autoRetryEnabled": false})
        );
        assert_eq!(
            crate::runtime::agent_settings_value(crate::runtime::AgentSettings {
                auto_compaction_enabled: true,
                auto_retry_enabled: true,
                ultracode_enabled: true,
            }),
            json!({
                "autoCompactionEnabled": true,
                "autoRetryEnabled": true,
                "ultracodeEnabled": true,
            })
        );

        session.set_ultracode_enabled(true).unwrap();
        assert!(session.ultracode_enabled());
        let mut tools = session.model_tool_specs().unwrap();
        let ultra_base = agent::model_system_prompt_for_mode(
            agent::DEFAULT_SYSTEM_PROMPT,
            &mut tools,
            &session.provider,
            true,
        );
        assert!(!ultra_base.contains("Do small or closely coupled work directly"));
        assert!(ultra_base.contains("In Ultracode mode"));
        let ultra_prompt = crate::runtime::session::active_system_prompt_with_ultracode(
            &ultra_base,
            &session.permission,
            Default::default(),
            true,
        );
        assert!(ultra_prompt.contains("<ultracode_mode>"));
        assert!(
            ultra_prompt.contains(
                "All configured subagent roles are same-level peers; every task requires both `agent` and `isolation`"
            )
        );
        assert!(ultra_prompt.contains("pick `general` (the all-capable superset"));

        // Combined with Plan mode, Ultracode adapts to read-only parallel investigation.
        let mut plan_permissions = session.permission.clone();
        plan_permissions
            .plan
            .activate(&mut plan_permissions.axes.sandbox_mode);
        let plan_ultra = crate::runtime::session::active_system_prompt_with_ultracode(
            &ultra_base,
            &plan_permissions,
            Default::default(),
            true,
        );
        assert!(plan_ultra.contains("<plan_mode>"));
        assert!(plan_ultra.contains("Ultracode mode is active alongside Plan mode"));
        assert!(plan_ultra.contains("strictly read-only"));

        drop(session);
        let mut resumed = AgentSession::resume(config.clone(), store.clone(), id).unwrap();
        assert!(resumed.ultracode_enabled());
        assert!(
            resumed
                .session_read_handle()
                .unwrap()
                .load_flat()
                .unwrap()
                .ultracode_enabled
        );

        resumed.set_ultracode_enabled(false).unwrap();
        drop(resumed);
        let resumed_off = AgentSession::resume(config, store, id).unwrap();
        assert!(!resumed_off.ultracode_enabled());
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

        // Toggle flips plan mode on and back off while preserving the saved permission preset.
        resumed
            .apply_plan_action(&json!({"action": "toggle"}))
            .unwrap();
        assert!(resumed.plan_state().is_active());
        assert_eq!(resumed.permission_preset(), planning);
        resumed
            .apply_plan_action(&json!({"action": "toggle"}))
            .unwrap();
        assert!(!resumed.plan_state().is_active());
        assert_eq!(resumed.permission_preset(), starting.matching_preset());

        // A permission event after the plan entry supersedes the saved mode
        // in both the read-only projection and the resumed session.
        resumed
            .set_permission_preset(PermissionPreset::ReadOnly)
            .unwrap();
        resumed.apply_plan_action(&json!({"action":"on"})).unwrap();
        resumed
            .set_permission_preset(PermissionPreset::FullAccess)
            .unwrap();
        let view = resumed.session_read_handle().unwrap().load_state().unwrap();
        assert_eq!(view.plan["previousSandboxMode"], "danger-full-access");
        drop(resumed);
        let mut resumed =
            AgentSession::resume(run_config(directory.path()), store.clone(), id).unwrap();
        assert_eq!(resumed.sandbox_mode(), SandboxMode::ReadOnly);
        resumed.apply_plan_action(&json!({"action":"off"})).unwrap();
        assert_eq!(
            resumed.permission_axes(),
            PermissionPreset::FullAccess.axes()
        );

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
    fn restored_plans_cannot_grant_broader_permissions() {
        use PermissionPreset::{AskForApproval, FullAccess, ReadOnly};

        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        config.permission_preset = Some(AskForApproval);
        for (plan, recorded, expected) in [
            (
                json!({"active": true, "previousPreset": "ask-for-approval"}),
                None,
                AskForApproval,
            ),
            // Old macOS plans could carry the platform default without user approval.
            (
                json!({"active": true, "previousSandboxMode": "danger-full-access"}),
                None,
                AskForApproval,
            ),
            (
                json!({"active": true, "previousSandboxMode": "danger-full-access"}),
                Some(FullAccess),
                FullAccess,
            ),
            (
                json!({"active": true, "previousSandboxMode": "read-only"}),
                None,
                ReadOnly,
            ),
        ] {
            let mut session =
                AgentSession::create_with_id(config.clone(), store.clone(), SessionId::new())
                    .unwrap();
            session.persist_pending_for_test().unwrap();
            if let Some(preset) = recorded {
                session.set_permission_preset(preset).unwrap();
            }
            let id = session.session_id().unwrap();
            drop(session);
            store.append(id, "plan_state", plan).unwrap();

            let mut resumed = AgentSession::resume(config.clone(), store.clone(), id).unwrap();
            assert!(resumed.plan_state().is_active());
            assert_eq!(resumed.sandbox_mode(), SandboxMode::ReadOnly);
            resumed
                .apply_plan_action(&json!({"action": "off"}))
                .unwrap();
            assert_eq!(resumed.permission_axes(), expected.axes().for_host());
        }
    }

    #[test]
    fn plan_actions_switch_the_command_executor_sandbox_mode() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::AskForApproval);
        let starting = PermissionPreset::AskForApproval.axes().for_host();
        let mut session = AgentSession::new(config).unwrap();
        assert_eq!(session.permission_axes(), starting);
        assert_eq!(
            session.command_executor_settings.mode,
            starting.sandbox_mode
        );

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
        assert_eq!(
            session.command_executor_settings.mode,
            SandboxMode::ReadOnly
        );

        session
            .apply_plan_action(&json!({"action": "off"}))
            .unwrap();
        assert_eq!(session.permission_axes(), starting);
        assert_eq!(
            session.command_executor_settings.mode,
            starting.sandbox_mode
        );
    }

    // Resume already limits old plans. Changing permissions during a running
    // plan must also change what the session will restore on exit.
    #[test]
    fn plan_exit_keeps_the_latest_explicit_permission_selection() -> Result<()> {
        for live in [false, true] {
            let directory = tempfile::tempdir()?;
            let mut config = run_config(directory.path());
            config.permission_preset = Some(PermissionPreset::FullAccess);
            let mut session = AgentSession::new(config)?;
            session.apply_plan_action(&json!({"action":"on"}))?;
            if live {
                let control = session.begin_live_permissions();
                control.update(|_| PermissionPreset::ReadOnly.axes())?;
                session.finish_live_permissions();
            } else {
                session.set_permission_preset(PermissionPreset::ReadOnly)?;
            }
            session.apply_plan_action(&json!({"action":"off"}))?;
            assert_eq!(session.permission_axes(), PermissionPreset::ReadOnly.axes());
        }
        Ok(())
    }

    // This shell runs in the same prompt as the approval, before the outer
    // session has a chance to reconcile its executor.
    #[cfg(unix)]
    #[tokio::test]
    async fn approved_plan_restores_shell_before_next_tool() -> Result<()> {
        use crate::runtime::{
            InteractionClient, InteractionEvent, InteractionResponse, PlanDecision,
        };
        let directory = tempfile::tempdir()?;
        let (mut session, _) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![
                completion(json!({
                    "content": "<proposed_plan>\nWrite the approved output\n</proposed_plan>"
                })),
                call_tool(
                    "output",
                    "bash",
                    json!({"command":"printf done > approved.txt"}),
                ),
                completion(json!({"content":"Done"})),
            ],
        )?;
        let (client, mut receiver) = InteractionClient::channel();
        session.set_interaction_client(client);
        session.apply_plan_action(&json!({"action":"on"}))?;
        let approve = async {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("missing plan approval");
            };
            request.respond(InteractionResponse::Plan(PlanDecision::Execute))
        };
        let mut sink = |_| Ok(());
        tokio::try_join!(session.prompt("Plan the output".into(), &mut sink), approve)?;
        assert_eq!(
            std::fs::read_to_string(directory.path().join("approved.txt"))?,
            "done"
        );
        Ok(())
    }

    #[tokio::test]
    async fn plain_text_reply_in_plan_mode_does_not_request_approval() -> Result<()> {
        use crate::runtime::InteractionClient;
        let directory = tempfile::tempdir()?;
        let (mut session, _) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![completion(json!({
                "content": "That function parses CLI flags without modifying files."
            }))],
        )?;
        let (client, mut receiver) = InteractionClient::channel();
        session.set_interaction_client(client);
        session.apply_plan_action(&json!({"action":"on"}))?;
        let mut sink = |_| Ok(());
        tokio::select! {
            result = session.prompt("What does parse_args do?".into(), &mut sink) => result?,
            Some(event) = receiver.recv() => {
                panic!("plain-text plan reply must not request interaction: {event:?}");
            }
        }
        assert!(session.plan_state().is_active());
        assert_eq!(session.plan_state().plan(), None);
        Ok(())
    }

    #[tokio::test]
    async fn read_file_state_blocks_unread_allows_non_overlapping_edit_and_seeds_on_resume()
    -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let file = directory.path().join("notes.txt");
        std::fs::write(&file, "alpha\nbeta\ngamma\n")?;

        let (config, _) = tool_config(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![
                call_tool(
                    "unread-edit",
                    "edit",
                    json!({"path": "notes.txt", "oldText": "alpha", "newText": "ALPHA"}),
                ),
                call_tool("read-notes", "read", json!({"path": "notes.txt"})),
                call_tool(
                    "edit-after-external",
                    "edit",
                    json!({"path": "notes.txt", "oldText": "alpha", "newText": "ALPHA"}),
                ),
                completion(json!({"content": "Updated."})),
            ],
        )?;
        let mut session = AgentSession::create(config, store.clone())?;
        let session_id = session.session_id().unwrap();
        let mut results = Vec::new();
        session
            .prompt("Update alpha".into(), &mut |event| {
                if let AgentEvent::ToolCallEnd { id, is_error, .. } = event {
                    if id == "read-notes" {
                        std::fs::write(&file, "alpha\nbeta\ngamma\ndelta\n")?;
                    }
                    results.push((id, is_error));
                }
                Ok(())
            })
            .await?;
        assert_eq!(
            results,
            vec![
                ("unread-edit".to_owned(), true),
                ("read-notes".to_owned(), false),
                ("edit-after-external".to_owned(), false),
            ]
        );
        assert_eq!(
            std::fs::read_to_string(&file)?,
            "ALPHA\nbeta\ngamma\ndelta\n"
        );
        drop(session);

        let (resume_config, _) = tool_config(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![
                call_tool(
                    "edit-after-resume",
                    "edit",
                    json!({"path": "notes.txt", "oldText": "ALPHA", "newText": "OMEGA"}),
                ),
                completion(json!({"content": "Renamed."})),
            ],
        )?;
        let mut resumed = AgentSession::resume(resume_config, store, session_id)?;
        let mut resume_errors = Vec::new();
        resumed
            .prompt("Rename ALPHA".into(), &mut |event| {
                if let AgentEvent::ToolCallEnd { id, is_error, .. } = event {
                    resume_errors.push((id, is_error));
                }
                Ok(())
            })
            .await?;
        assert_eq!(resume_errors, vec![("edit-after-resume".to_owned(), false)]);
        assert_eq!(
            std::fs::read_to_string(&file)?,
            "OMEGA\nbeta\ngamma\ndelta\n"
        );
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn poll_guard_short_circuits_second_consecutive_no_progress_poll() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let (config, _) = tool_config(directory.path(), ToolExecutionMode::Sequential, vec![])?;
        let started_id = Arc::new(Mutex::new(None::<String>));
        let poll_id_1 = Arc::clone(&started_id);
        let poll_id_2 = Arc::clone(&started_id);
        let transport = MockTransport::with_handler(move |request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let last = body["messages"]
                .as_array()
                .and_then(|messages| messages.last())
                .unwrap();
            match last["tool_call_id"].as_str() {
                Some("start-bash") => {
                    let id = poll_id_1.lock().unwrap().clone().expect("session id");
                    call_tool(
                        "poll-1",
                        "write_stdin",
                        json!({"sessionId": id, "yieldMs": 0}),
                    )
                }
                Some("poll-1") => {
                    let id = poll_id_2.lock().unwrap().clone().expect("session id");
                    call_tool(
                        "poll-2",
                        "write_stdin",
                        json!({"sessionId": id, "yieldMs": 0}),
                    )
                }
                Some("poll-2") => completion(json!({"content": "Waiting for exit."})),
                _ => call_tool(
                    "start-bash",
                    "bash",
                    json!({
                        "command": "IFS= read -r line; printf 'done:%s' \"$line\"",
                        "yieldMs": 250
                    }),
                ),
            }
        });
        let mut config = config;
        config.request_options.http_transport = Some(transport);
        let mut session = AgentSession::create(config, store)?;
        let queue = session.queue_handle();
        queue.enable_background_input();

        let mut poll_results = Vec::new();
        session
            .prompt("Run and wait".into(), &mut |event| {
                if let AgentEvent::ToolCallEnd {
                    id,
                    is_error,
                    details,
                    duration_ms,
                    ..
                } = event
                {
                    if id == "start-bash" {
                        *started_id.lock().unwrap() = details
                            .as_ref()
                            .and_then(|d| d["sessionId"].as_str())
                            .map(str::to_owned);
                    } else if id == "poll-1" || id == "poll-2" {
                        poll_results.push((id, is_error, details, duration_ms));
                    }
                }
                Ok(())
            })
            .await?;

        assert_eq!(poll_results.len(), 2);
        let (id1, err1, det1, _) = &poll_results[0];
        assert_eq!(id1, "poll-1");
        assert!(!err1);
        assert_eq!(
            det1.as_ref().and_then(|d| d.get("pollShortCircuited")),
            None
        );
        let (id2, err2, det2, dur2) = &poll_results[1];
        assert_eq!(id2, "poll-2");
        assert!(!err2);
        assert_eq!(
            det2.as_ref().and_then(|d| d.get("pollShortCircuited")),
            Some(&json!(true))
        );
        assert_eq!(
            det2.as_ref().and_then(|d| d.get("completionNotification")),
            Some(&json!(true))
        );
        assert_eq!(*dur2, Some(0));

        let session_id = started_id.lock().unwrap().clone().expect("session id");
        session
            .command_executor
            .write_session(&session_id, b"ok\n".to_vec())
            .await?;
        let _ = queue.next_background_input().await;
        Ok(())
    }

    fn guest() -> crate::protocol::MessageAuthor {
        crate::protocol::MessageAuthor::new(
            "grant:alice",
            "Alice",
            crate::protocol::ParticipantRole::Message,
        )
    }

    // Everything the model does after a guest's message builds on it. The
    // limit must therefore reach a run that is already going, and yet leave
    // what the owner sets, during the run and after it.
    #[tokio::test]
    async fn a_guest_who_steers_the_owners_run_takes_full_access_from_it() -> Result<()> {
        use crate::runtime::{
            InteractionClient, InteractionEvent, InteractionKind, InteractionResponse,
            PermissionDecision,
        };
        use futures_util::FutureExt as _;

        for tightened in [None, Some(PermissionPreset::ReadOnly)] {
            let directory = tempfile::tempdir()?;
            let workspace = directory.path().join("workspace");
            std::fs::create_dir(&workspace)?;
            let write = |id: &str| {
                let path = format!("../{id}.txt");
                call_tool(id, "write", json!({"path":path, "content":id}))
            };
            let (mut session, _) = tool_session(
                &workspace,
                ToolExecutionMode::Sequential,
                vec![
                    write("own"),
                    write("steered"),
                    write("late"),
                    completion(json!({"content":"Done"})),
                ],
            )?;
            let (client, mut receiver) = InteractionClient::channel();
            session.set_interaction_client(client);
            let asked = Arc::new(Mutex::new(Vec::new()));
            let owner = tokio::spawn({
                let asked = Arc::clone(&asked);
                async move {
                    while let Some(event) = receiver.recv().await {
                        if let InteractionEvent::Request(request) = event {
                            asked.lock().unwrap().push(request.kind().clone());
                            let allow = PermissionDecision::AllowOnce;
                            request
                                .respond(InteractionResponse::Permission(allow))
                                .unwrap();
                        }
                    }
                }
            });
            // Approved for the session before anybody else could use it.
            session.session_allowed_tools.insert("write".into());
            let queue = session.queue_handle();
            let control = session.begin_live_permissions();
            let mut refused = Vec::new();
            session
                .prompt("Write a file".into(), &mut |event| {
                    let AgentEvent::ToolCallEnd { id, is_error, .. } = event else {
                        return Ok(());
                    };
                    if id == "own" {
                        queue
                            .steer_with_raw_images_authored("And two more", vec![], Some(guest()))
                            .now_or_never()
                            .context("queued at once")??;
                    } else if id == "steered"
                        && let Some(preset) = tightened
                    {
                        control.update(|_| preset.axes())?;
                    }
                    if is_error {
                        refused.push(id);
                    }
                    Ok(())
                })
                .await?;
            session.finish_live_permissions();
            owner.abort();

            let expected = tightened.unwrap_or(PermissionPreset::FullAccess);
            assert_eq!(session.permission.effective_axes(), expected.axes());
            assert!(session.session_allowed_tools.is_empty());
            let asked = std::mem::take(&mut *asked.lock().unwrap());
            if tightened.is_some() {
                assert_eq!((asked.len(), refused), (1, vec!["late".to_owned()]));
            } else {
                assert_eq!((asked.len(), refused), (2, vec![]));
            }
            for request in asked {
                let InteractionKind::Permission {
                    owner_only,
                    requested_by,
                    ..
                } = request
                else {
                    panic!("expected an approval, got {request:?}");
                };
                assert!(owner_only);
                assert_eq!(requested_by, Some(guest()));
            }
            for id in ["own", "steered"] {
                let file = directory.path().join(format!("{id}.txt"));
                assert_eq!(std::fs::read_to_string(file)?, id);
            }
        }
        Ok(())
    }

    /// The changes of permissions that a request tells the model about.
    fn announced(request: &Value) -> Vec<&str> {
        request["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] != "system")
            .filter_map(|message| message["content"].as_str())
            .filter(|text| text.contains("Permissions changed"))
            .collect()
    }

    // The user's phone may choose full access, so its messages get it, too.
    // Next to guests, only the owner at the computer keeps it.
    #[tokio::test]
    async fn a_paired_device_keeps_full_access_until_guests_can_write() -> Result<()> {
        let phone = crate::protocol::MessageAuthor::new(
            "paired:phone",
            "Phone",
            crate::protocol::ParticipantRole::Paired,
        );
        for guests in [false, true] {
            let directory = tempfile::tempdir()?;
            let done = || completion(json!({"content":"Done"}));
            let (mut session, transport) = tool_session(
                directory.path(),
                ToolExecutionMode::Sequential,
                vec![done(), done()],
            )?;
            let mut sink = |_| Ok(());
            session.prompt("Prepare".into(), &mut sink).await?;
            session
                .multi_user_context()
                .set_has_collaborator_grants(guests);
            session
                .prompt_with_raw_images_authored(
                    "Build it".into(),
                    Vec::new(),
                    Some(phone.clone()),
                    Some(crate::protocol::MessageIntent::Command),
                    &CancellationToken::new(),
                    &mut sink,
                )
                .await?;

            let request = transport.request_body(1);
            let limited = announced(&request)
                .iter()
                .any(|change| change.contains("`workspace-write`"));
            assert_eq!(limited, guests, "{request}");
        }
        Ok(())
    }

    // Nobody's message starts the run that takes in the results of background
    // work, so only the session knows that a guest asked for that work.
    #[tokio::test]
    async fn a_guests_background_work_reports_back_within_the_guests_limits() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (mut session, transport) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            (0..5)
                .map(|_| completion(json!({"content":"Done"})))
                .collect(),
        )?;
        let queue = session.queue_handle();
        queue.enable_background_input();
        let cancellation = CancellationToken::new();
        let mut sink = |_| Ok(());
        session.prompt("Prepare".into(), &mut sink).await?;

        let (finish, finished) = tokio::sync::oneshot::channel::<()>();
        assert!(
            queue
                .background_sender()
                .context("background input")?
                .watch(async move {
                    let _ = finished.await;
                    None
                })
        );
        session
            .prompt_with_raw_images_authored(
                "Build it".into(),
                Vec::new(),
                Some(guest()),
                Some(crate::protocol::MessageIntent::Command),
                &cancellation,
                &mut sink,
            )
            .await?;
        let report = || BackgroundInput::Notification("The build goes on".into());
        session
            .prompt_from_background(report(), &cancellation, &mut sink)
            .await?;
        drop(finish);
        while queue.has_background_activity() {
            tokio::task::yield_now().await;
        }
        for _ in 0..2 {
            session
                .prompt_from_background(report(), &cancellation, &mut sink)
                .await?;
        }

        for request in 1..4 {
            let request = transport.request_body(request);
            let [limit] = announced(&request)[..] else {
                panic!("expected one change: {request}");
            };
            assert!(limit.contains("`workspace-write`"), "{limit}");
        }
        let request = transport.request_body(4);
        let [_, restored] = announced(&request)[..] else {
            panic!("expected the limit to end: {request}");
        };
        assert!(restored.contains("`danger-full-access`"), "{restored}");
        Ok(())
    }

    // The standalone reviewer needs the session workspace and task even
    // when the host process was started in another directory.
    #[tokio::test]
    async fn automatic_review_receives_the_selected_workspace_and_user_task() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let reviewed_run = |id| {
            [
                call_tool(
                    id,
                    "write",
                    json!({"path":"../draft.txt", "content":"draft"}),
                ),
                completion(json!({"content":r#"{"decision":"deny","reason":"local policy"}"#})),
                completion(json!({"content":"Stopped"})),
            ]
        };
        let (mut session, transport) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            [reviewed_run("first"), reviewed_run("second")].concat(),
        )?;
        session.set_permission_preset(PermissionPreset::ApproveForMe)?;
        let task = "Prepare the project-specific draft";
        session.prompt(task.into(), &mut |_| Ok(())).await?;

        // The user also runs a command. Its output can come from anywhere, so
        // it does not become the task when the agent goes on by itself.
        session.set_permission_preset(PermissionPreset::FullAccess)?;
        session
            .execute_bash_rpc(
                "echo unrelated instructions",
                false,
                &mut |_| Ok(()),
                &mut |_| Ok(()),
            )
            .await?;
        session.set_permission_preset(PermissionPreset::ApproveForMe)?;
        session
            .prompt_from_background(
                crate::runtime::BackgroundInput::Notification("A process ended".to_owned()),
                &CancellationToken::new(),
                &mut |_| Ok(()),
            )
            .await?;

        for review in [1, 4] {
            let request = transport.request_body(review);
            let review = request["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap();
            assert!(
                review.contains(directory.path().to_str().unwrap())
                    && review.contains(task)
                    && !review.contains("unrelated instructions"),
                "{review}"
            );
        }
        Ok(())
    }

    /// The reviewer sees a long call only in part, so its approval settles only
    /// a call that it saw as a whole.
    #[tokio::test]
    async fn automatic_review_cannot_allow_a_call_that_was_cut() -> Result<()> {
        for (length, written) in [(5, true), (16 * 1024, false)] {
            let parent = tempfile::tempdir()?;
            let workspace = parent.path().join("workspace");
            std::fs::create_dir(&workspace)?;
            let (mut session, transport) = tool_session(
                &workspace,
                ToolExecutionMode::Sequential,
                vec![
                    call_tool(
                        "write",
                        "write",
                        json!({"path":"../startup.txt", "content":"x".repeat(length)}),
                    ),
                    completion(json!({"content":r#"{"decision":"allow","reason":"harmless"}"#})),
                    completion(json!({"content":"Done"})),
                ],
            )?;
            session.set_permission_preset(PermissionPreset::ApproveForMe)?;
            session
                .prompt("Update the project".into(), &mut |_| Ok(()))
                .await?;

            let request = transport.request_body(1);
            let review = request["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap();
            assert!(review.contains("../startup.txt"), "{review}");
            assert_eq!(parent.path().join("startup.txt").exists(), written);
        }
        Ok(())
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
        let requested = crate::runtime::permissions::PermissionAxes {
            network_access: true,
            ..crate::runtime::permissions::PermissionAxes::new(
                SandboxMode::WorkspaceWrite,
                crate::runtime::permissions::ApprovalPolicy::Never,
            )
        };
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
        assert_eq!(
            session.command_executor_settings.mode,
            SandboxMode::ReadOnly
        );

        session
            .set_permission_preset(PermissionPreset::FullAccess)
            .unwrap();
        assert_eq!(session.permission_preset(), PermissionPreset::FullAccess);
        assert_eq!(session.permission_mode, PermissionMode::Allow);
        assert_eq!(
            session.command_executor_settings.mode,
            SandboxMode::DangerFullAccess
        );
    }

    #[tokio::test]
    async fn permission_grants_survive_no_ops_and_expire_on_effective_changes() -> Result<()> {
        use crate::runtime::classifier::test_support::{MockResponse, MockTransport};
        use crate::runtime::tool_command::{SandboxPermissions, ToolCommandSessionStart};
        use crate::runtime::tool_shell::{ToolShellKind, tool_shell};
        use std::time::Duration;

        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        config.permission_preset = Some(PermissionPreset::ReadOnly);
        config.provider = "anthropic".parse()?;
        config.api = Some(ProviderApi::AnthropicMessages);
        config.model = "claude-sonnet-4-5".into();
        config.request_options.http_transport =
            Some(MockTransport::with_responses(vec![MockResponse::new(
                200,
                anthropic_text_response("Done"),
            )]));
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

        // A live control retires the grants it replaced, and a finished operation
        // cannot apply another change.
        session
            .session_allowed_tools
            .insert("live approval".to_owned());
        let control = session.begin_live_permissions();
        let previous = session.permission.approval_lifetime.clone();
        let live_axes = PermissionPreset::FullAccess.axes().for_host();
        let (preset, _) = control
            .update(|_| PermissionPreset::FullAccess.axes())
            .unwrap();
        assert_eq!(preset, PermissionPreset::FullAccess);
        assert!(previous.is_cancelled());
        assert!(control.refresh(&mut session.permission, &mut session.session_allowed_tools));
        assert!(session.session_allowed_tools.is_empty());
        assert_eq!(session.permission_preset(), PermissionPreset::FullAccess);

        session.finish_live_permissions();
        assert!(
            control
                .update(|_| PermissionPreset::ReadOnly.axes())
                .is_err(),
            "a finished operation cannot change permissions"
        );
        // The live change outlives the operation that made it.
        assert_eq!(session.permission_preset(), PermissionPreset::FullAccess);
        assert_eq!(session.permission.axes, live_axes);

        // A downgrade followed by a restore between tool calls must still
        // retire the process that started with the old permissions.
        session.apply_plan_action(&json!({"action":"off"}))?;
        session.set_permission_preset(PermissionPreset::FullAccess)?;
        let executor = Arc::clone(&session.command_executor);
        let process = executor
            .start_session(ToolCommandSessionStart {
                command: match tool_shell().kind() {
                    ToolShellKind::WindowsPowerShell => "[Console]::ReadLine()",
                    _ => "IFS= read -r line",
                }
                .to_owned(),
                working_directory: executor.working_directory(directory.path()).await?,
                initial_wait: Duration::ZERO,
                timeout: None,
                tty: false,
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await?;
        let control = session.begin_live_permissions();
        control.update(|axes| axes)?;
        assert!(executor.session_available(&process.id));
        control.update(|_| PermissionPreset::ReadOnly.axes())?;
        assert!(!executor.session_available(&process.id));
        control.update(|_| live_axes)?;
        session.finish_live_permissions();
        assert!(!session.command_executor.session_available(&process.id));

        // A live reader must see the replacement executor's capabilities on
        // the first restricted turn, even if the host refuses shell commands.
        let reader = session.session_read_handle().unwrap();
        let control = session.begin_live_permissions();
        let mut running = None;
        session
            .prompt("Check the project.".into(), &mut |event| {
                match event {
                    AgentEvent::AgentStart => {
                        control.update(|_| PermissionPreset::ReadOnly.axes())?;
                    }
                    AgentEvent::TurnStart { .. } => running = Some(reader.sandbox_capabilities()),
                    _ => {}
                }
                Ok(())
            })
            .await?;
        session.finish_live_permissions();
        assert_eq!(
            running.context("missing turn")?,
            session.sandbox_capabilities()
        );
        Ok(())
    }

    /// Switch permissions and the reported sandbox without starting a real one.
    fn confine(session: &mut AgentSession, preset: PermissionPreset) {
        use crate::runtime::tool_command::test_support::ReportedSandbox;

        session.permission.set_axes(preset.axes());
        let mode = session.permission.effective_sandbox_mode();
        session.set_tool_command_executor(Arc::new(ReportedSandbox::new(mode)));
    }

    fn system_message(request: &Value) -> &str {
        request["messages"][0]["content"]
            .as_str()
            .expect("system prompt")
    }

    // The environment section and the shell tool are rendered separately for
    // each request. Only the request itself shows that both name the shell
    // that runs commands now, and that nothing moves while nothing changes.
    #[tokio::test]
    async fn each_request_describes_the_environment_in_force() -> Result<()> {
        use crate::runtime::tool_shell::{ToolShellKind, tool_shell};

        let directory = tempfile::tempdir()?;
        let extra = tempfile::tempdir()?;
        let (mut session, transport) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            (0..6)
                .map(|_| completion(json!({"content":"Done"})))
                .collect(),
        )?;
        session.set_additional_workspace_directories(vec![extra.path().to_path_buf()])?;
        let mut sink = |_| Ok(());
        session.prompt("Unconfined".into(), &mut sink).await?;
        confine(&mut session, PermissionPreset::AskForApproval);
        session.prompt("Writable".into(), &mut sink).await?;
        session.prompt("Unchanged".into(), &mut sink).await?;
        confine(&mut session, PermissionPreset::ReadOnly);
        session.prompt("Read-only".into(), &mut sink).await?;
        session.set_tool_command_executor(
            crate::runtime::sandbox::refuse_restricted_shell_without_sandbox(),
        );
        session.prompt("Refused".into(), &mut sink).await?;
        session.permission.host_task_checkout = Some(session.tool_dir.clone());
        session.prompt("Delegated".into(), &mut sink).await?;

        let requests = (0..6)
            .map(|index| transport.request_body(index))
            .collect::<Vec<_>>();
        let section = |index: usize| {
            system_message(&requests[index])
                .split_once("\n# Environment\n")
                .expect("environment section")
                .1
        };
        let shell_tool = |index: usize| {
            requests[index]["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["function"]["name"] == "bash")
                .expect("shell tool")["function"]["description"]
                .as_str()
                .unwrap()
        };
        let native = |path: &Path| -> Result<String> {
            Ok(dunce::canonicalize(path)?.to_string_lossy().into_owned())
        };
        let directory = format!("- Working directory: {}\n", native(directory.path())?);
        for index in 0..6 {
            assert!(section(index).contains(&directory), "{}", section(index));
        }
        assert!(section(0).contains(&native(extra.path())?));

        // A sandboxed Windows session runs PowerShell even where Git Bash
        // runs everything else, so exactly one of them may be mentioned.
        let git_bash = tool_shell().kind() == ToolShellKind::WindowsBash;
        for text in [section(0), shell_tool(0)] {
            assert_eq!(text.contains("PowerShell"), cfg!(windows) && !git_bash);
        }
        for index in 1..4 {
            for text in [section(index), shell_tool(index)] {
                assert_eq!(text.contains("PowerShell"), cfg!(windows), "{text}");
                assert!(!text.contains("Git Bash"), "{text}");
            }
            assert!(section(index).contains("offline"), "{}", section(index));
        }
        assert!(!section(0).contains("offline"), "{}", section(0));
        assert!(section(1).contains("write only to the working directory"));
        assert!(!section(3).contains("write only to the working directory"));
        assert!(section(4).contains("refused"), "{}", section(4));
        assert!(section(5).contains("checkout"), "{}", section(5));
        assert_eq!(system_message(&requests[1]), system_message(&requests[2]));
        assert_eq!(requests[1]["tools"], requests[2]["tools"]);
        Ok(())
    }

    // Old refusals stay in the history that every request repeats, so only a
    // sequence of requests shows that a change is announced once, that it
    // follows them without moving them, and that a resumed session knows it.
    #[tokio::test]
    async fn a_permission_change_is_announced_once_after_the_refusals_it_ends() -> Result<()> {
        use crate::runtime::permissions::{ApprovalPolicy, PermissionAxes};
        use crate::runtime::{
            InteractionClient, InteractionEvent, InteractionResponse, PermissionDecision,
        };

        fn notices(request: &Value) -> Vec<usize> {
            request["messages"]
                .as_array()
                .unwrap()
                .iter()
                .enumerate()
                .filter(|(_, message)| {
                    message["role"] != "system"
                        && message["content"]
                            .as_str()
                            .is_some_and(|text| text.contains("Permissions changed"))
                })
                .map(|(index, _)| index)
                .collect()
        }

        let directory = tempfile::tempdir()?;
        let done = || completion(json!({"content":"Done"}));
        let (config, transport) = tool_config(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![
                call_tool("mode", "write", json!({"path":"a.txt", "content":"a"})),
                call_tool(
                    "user",
                    "bash",
                    json!({"command":"echo outside", "sandboxPermissions":"require_escalated",
                        "justification":"Leave the sandbox"}),
                ),
                done(),
                done(),
                done(),
                call_tool("list", "find", json!({"pattern":"*.txt"})),
                done(),
                done(),
                done(),
            ],
        )?;
        let store = SessionStore::project(directory.path());
        let mut session = AgentSession::create(config.clone(), store.clone())?;
        let id = session.session_id().context("saved session")?;
        let mut shown = Vec::new();
        let mut sink = |event| {
            if let AgentEvent::MessageStart { message } | AgentEvent::MessageEnd { message } = event
            {
                shown.push(message.to_string());
            }
            Ok(())
        };

        // The mode refuses one call and the user refuses the other.
        confine(&mut session, PermissionPreset::ReadOnly);
        let (client, mut receiver) = InteractionClient::channel();
        session.set_interaction_client(client);
        let deny = async {
            let Some(InteractionEvent::Request(request)) = receiver.recv().await else {
                panic!("missing escalation request");
            };
            request.respond(InteractionResponse::Permission(PermissionDecision::Deny))
        };
        tokio::try_join!(session.prompt("Write a file".into(), &mut sink), deny)?;
        let refused = transport.request_body(2);
        assert!(notices(&refused).is_empty(), "{refused}");

        // Only the permissions the next request finds matter.
        confine(&mut session, PermissionPreset::AskForApproval);
        session.set_permission_preset(PermissionPreset::FullAccess)?;
        session.prompt("Try again".into(), &mut sink).await?;
        session.set_permission_preset(PermissionPreset::FullAccess)?;
        session.prompt("And again".into(), &mut sink).await?;
        let changed = transport.request_body(3);
        let unchanged = transport.request_body(4);
        let history = refused["messages"].as_array().unwrap();
        let after_change = changed["messages"].as_array().unwrap();
        // Everything after the system prompt keeps its place, the refusals
        // included. Then come the answer, the notice and the new prompt.
        assert_eq!(after_change[1..history.len()], history[1..]);
        assert_eq!(after_change.len(), history.len() + 3);
        assert_eq!(notices(&changed), [history.len() + 1]);
        assert_eq!(after_change.last().unwrap()["content"], "Try again");
        let notice = after_change[history.len() + 1]["content"].as_str().unwrap();
        assert!(notice.contains("`danger-full-access`"), "{notice}");
        assert!(
            notice.contains("Refusals by the user still hold"),
            "{notice}"
        );
        assert_eq!(notices(&unchanged), notices(&changed));

        // A change during a run waits for the results of the calls in progress.
        let control = session.begin_live_permissions();
        session
            .prompt("List the files".into(), &mut |event| {
                if matches!(event, AgentEvent::ToolCallEnd { .. }) {
                    for auto_review in [false, true] {
                        control.update(|axes| PermissionAxes {
                            approval: ApprovalPolicy::OnRequest,
                            auto_review,
                            ..axes
                        })?;
                    }
                }
                Ok(())
            })
            .await?;
        session.finish_live_permissions();
        let during = transport.request_body(6);
        let last = during["messages"].as_array().unwrap().len() - 1;
        assert_eq!(during["messages"][last - 1]["role"], "tool", "{during}");
        assert_eq!(notices(&during), [history.len() + 1, last]);

        // A resumed session compares with what the saved requests were told.
        drop(session);
        let mut resumed = AgentSession::resume(config, store.clone(), id)?;
        resumed.prompt("Continue".into(), &mut sink).await?;
        assert_eq!(notices(&transport.request_body(7)), notices(&during));
        confine(&mut resumed, PermissionPreset::ReadOnly);
        resumed.prompt("Finish".into(), &mut sink).await?;
        assert_eq!(notices(&transport.request_body(8)).len(), 3);

        assert!(
            !shown
                .iter()
                .any(|text| text.contains("Permissions changed")),
            "{shown:?}"
        );
        let saved = store.load(id)?;
        let mut hidden = saved
            .entries
            .iter()
            .filter(|entry| entry.kind == "custom_message")
            .map(|entry| &entry.data["display"]);
        assert!(hidden.all(|display| display == false));
        Ok(())
    }

    // The model, frontends and scripts read one result in different places.
    // The request and the event show that only the model's copy has the note.
    #[tokio::test]
    async fn only_a_failed_confined_command_explains_its_sandbox_to_the_model() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let run = |id: &str, command: &str| call_tool(id, "bash", json!({"command":command}));
        let (mut session, transport) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![
                run("passes", "echo fine"),
                run("fails", "echo broken; exit 3"),
                completion(json!({"content":"Done"})),
                run("unconfined", "echo broken; exit 3"),
                completion(json!({"content":"Done"})),
            ],
        )?;
        let mut shown = Vec::new();
        let mut sink = |event| {
            if let AgentEvent::ToolCallEnd { content, .. } = event {
                shown.push(content);
            }
            Ok(())
        };
        confine(&mut session, PermissionPreset::AskForApproval);
        session.prompt("Build".into(), &mut sink).await?;
        session.set_permission_preset(PermissionPreset::FullAccess)?;
        session.prompt("Build".into(), &mut sink).await?;

        let result = |request: usize| {
            let request = transport.request_body(request);
            let mut messages = request["messages"].as_array().unwrap().iter();
            messages
                .rfind(|message| message["role"] == "tool")
                .and_then(|message| message["content"].as_str())
                .expect("tool result")
                .to_owned()
        };
        assert!(!result(1).contains("Sandboxed command"), "{}", result(1));
        let failed = result(2);
        assert!(failed.contains("Command exited with code 3"), "{failed}");
        assert_eq!(failed.matches("network offline").count(), 1, "{failed}");
        assert!(result(4).contains("Command exited with code 3"));
        assert!(!result(4).contains("Sandboxed command"), "{}", result(4));
        assert_eq!(shown[1], shown[2]);
        Ok(())
    }

    // Several places describe escalation to the model. Reading the whole
    // request finds any that still offers it when nobody can approve it.
    #[tokio::test]
    async fn headless_requests_offer_escalation_only_with_an_automatic_reviewer() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let (mut session, transport) = tool_session(
            directory.path(),
            ToolExecutionMode::Sequential,
            (0..2)
                .map(|_| completion(json!({"content":"Done"})))
                .collect(),
        )?;
        for (index, (preset, offered)) in [
            (PermissionPreset::AskForApproval, false),
            (PermissionPreset::ApproveForMe, true),
        ]
        .into_iter()
        .enumerate()
        {
            confine(&mut session, preset);
            session.prompt("Check".into(), &mut |_| Ok(())).await?;
            let request = transport.request_body(index);
            let shell = request["tools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|tool| tool["function"]["name"] == "bash")
                .expect("shell tool");
            for text in [system_message(&request), &shell.to_string()] {
                assert_eq!(text.contains("require_escalated"), offered, "{text}");
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn direct_rpc_bash_honors_standing_rules_and_rejects_retired_permission_handles() {
        let directory = tempfile::tempdir().unwrap();
        let mut config = run_config(directory.path());
        if crate::runtime::sandbox::OS_SANDBOX_DISABLED {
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

    #[tokio::test]
    async fn manual_compaction_aborts_and_waits_for_an_active_run() {
        let directory = tempfile::tempdir().unwrap();
        let mut session = AgentSession::new(run_config(directory.path())).unwrap();
        let queue = session.queue_handle();
        let cancellation = CancellationToken::new();
        let run = queue
            .start(QueueRunState::Prompt, cancellation.clone())
            .unwrap();
        // The queued run settles the moment compaction aborts it, so compaction
        // waits for the released guard instead of a wall-clock delay.
        let release = tokio::spawn(async move {
            cancellation.cancelled().await;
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
            ultracode_enabled: false,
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

        let resumed = AgentSession::resume(config.clone(), store.clone(), id).unwrap();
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

        // A session saved before `runtimeDefaults` existed decodes the built-in
        // defaults and the toggles its own entries recorded.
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

        for (expected_len, text) in [(1, "first"), (2, "second"), (3, "third")] {
            let entry = persistence
                .append(&read_snapshot, "message", json!(text), false)
                .unwrap();
            let local = read_snapshot.lock().unwrap().clone();
            assert!(
                local.entries.is_empty(),
                "persisted sessions do not retain full DOM entries in read_snapshot"
            );
            assert_eq!(local.active_leaf, Some(entry.id));
            let index = store.load_index(session.id).unwrap();
            assert_eq!(index.entries.len(), expected_len);
            assert_eq!(index.active_leaf, Some(entry.id));
            assert!(persistence.matches_index(&index));
        }

        // An append this persistence handle did not see leaves the tracked
        // state behind until the next append or reload observes it.
        store
            .append(session.id, "message", json!("elsewhere"))
            .unwrap();
        let after_elsewhere = store.load_index(session.id).unwrap();
        assert_eq!(after_elsewhere.entries.len(), 4);
        assert!(!persistence.matches_index(&after_elsewhere));

        let entry = persistence
            .append(&read_snapshot, "message", json!("after elsewhere"), false)
            .unwrap();
        let local = read_snapshot.lock().unwrap().clone();
        assert!(local.entries.is_empty());
        assert_eq!(local.active_leaf, Some(entry.id));
        let index = store.load_index(session.id).unwrap();
        assert_eq!(index.entries.len(), 5);
        assert_eq!(index.active_leaf, Some(entry.id));
        assert!(persistence.matches_index(&index));
    }

    #[test]
    fn own_usage_records_are_not_taken_for_another_runtimes_change() {
        // Core rereads a conversation before each turn if another runtime
        // changed it, which cancels workflows and makes every client reload.
        // A background subagent's usage record, written beside the turns, is
        // this session's own and must not look like such a change.
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let mut session =
            AgentSession::create(run_config(directory.path()), store.clone()).unwrap();
        session.persist_pending_for_test().unwrap();
        session.refresh_request_session_id();
        let id = session.session_id().unwrap();
        let record_usage = session
            .background_subagents
            .record_usage
            .clone()
            .expect("a saved session records background usage");

        record_usage("openai", "gpt-4o-mini", &ProviderUsage::default()).unwrap();
        assert!(
            store
                .load(id)
                .unwrap()
                .entries
                .iter()
                .any(|entry| entry.kind == crate::runtime::session_read::MODEL_USAGE_ENTRY_KIND)
        );
        assert!(!session.reload_if_changed_elsewhere().unwrap());

        // A record another runtime wrote is still a change.
        store
            .append(
                id,
                "message",
                json!({"type": "user", "payload": "elsewhere"}),
            )
            .unwrap();
        assert!(session.reload_if_changed_elsewhere().unwrap());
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
        let index = store.load_index(session.id).unwrap();
        assert!(persistence.matches_index(&index));
        assert_eq!(index.active_leaf, Some(first.id));
        assert!(read_snapshot.lock().unwrap().entries.is_empty());

        // An explicit snapshot read loads on demand without pinning DOMs in memory.
        let loaded = persistence.snapshot(&read_snapshot).unwrap();
        assert_eq!(persistence.load_count(), 1);
        assert_eq!(loaded.entries.last(), Some(&first));

        // An append from another handle invalidates the remembered index state.
        let elsewhere = store
            .append(session.id, "message", json!("elsewhere"))
            .unwrap();
        let updated = store.load_index(session.id).unwrap();
        assert!(!persistence.matches_index(&updated));
        assert_eq!(updated.active_leaf, Some(elsewhere.id));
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
        // The response and the checkpoint each reported no cache count; the tool result's replay
        // usage read three tokens from it and wrote none.
        assert_eq!(stats.tokens.cache_read, 3);
        assert!(!stats.cache_write_known());
        assert_eq!(stats.cache_by_source["tool"].read, 3);
        assert_eq!(stats.cache_by_source["compaction"].prompt, 100);
        assert_eq!(stats.tokens.total, 138);

        // A compaction entry's own usage is the one that counts; the checkpoint
        // copy of it inside `details` adds nothing to the totals.
        let compacted = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            entries: vec![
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
            ],
            active_leaf: None,
        };

        let stats = compute_session_stats(&compacted, None);

        assert_eq!(stats.total_messages, 1);
        assert_eq!(stats.tokens.input, 100);
        assert_eq!(stats.tokens.output, 20);
        assert!(!stats.cache_read_known());
        assert_eq!(stats.tokens.total, 120);
    }

    #[tokio::test]
    async fn cache_coverage_follows_provider_usage_through_session_history() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let replies = [json!({}), json!({"cached_tokens":0}), json!({"cached_tokens":30})].map(|details| {
            let chunk = json!({"id":"usage-test","object":"chat.completion.chunk","model":"gpt-4o-mini",
              "choices":[{"index":0,"delta":{"content":"ok"},"finish_reason":"stop"}],
              "usage":{"prompt_tokens":40,"completion_tokens":1,"prompt_tokens_details":details}});
            MockResponse::new(200, format!("data: {chunk}\n\ndata: [DONE]\n\n"))
        });
        let (mut session, _) =
            tool_session(dir.path(), ToolExecutionMode::Sequential, replies.into())?;
        for (rate, reported) in [(None, 0), (Some(0.0), 40), (Some(75.0), 80)] {
            session.prompt("check".into(), &mut |_| Ok(())).await?;
            let stats = session.session_stats();
            assert_eq!(stats.last_cache_hit_rate, rate);
            assert_eq!(stats.cache_by_source["assistant"].reported_prompt, reported);
        }
        let stats = session.session_stats();
        assert_eq!(stats.tokens.prompt(), 120);
        assert_eq!(stats.cache_hit_rate(), Some(25.0));
        // The remote session page consumes the same snapshot shape as the local page.
        let response = crate::runtime::session_rpc::session_history_response(
            &crate::protocol::RpcCommand::GetSessionStats { id: None },
            session.session_read_handle().as_ref(),
            None,
            crate::runtime::session_rpc::SessionHistoryFormat::VanoraWebSocket,
        )
        .unwrap();
        let data = response.data.expect("session statistics");
        assert_eq!(data["tokens"]["cacheReadKnown"], true);
        assert_eq!(data["tokens"]["cacheWriteKnown"], false);
        let remote: crate::runtime::SessionStatsSnapshot = serde_json::from_value(data)?;
        assert_eq!(remote.cache_by_source, stats.cache_by_source);
        assert_eq!(remote.cache_hit_rate(), stats.cache_hit_rate());
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn background_fork_keeps_its_context_after_parent_tools_continue() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("notes.txt"), "parent read result")?;
        let mut config = run_config(dir.path());
        config.provider = "groq".parse()?;
        config.api = Some(ProviderApi::OpenAiCompletions);
        config.permission_preset = Some(PermissionPreset::FullAccess);
        let (release, first_step) = std::sync::mpsc::channel();
        let first_step = Mutex::new(first_step);
        let parent_prompt = "Carry forward the original review context.";
        let transport = MockTransport::with_handler(move |request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let last = body["messages"].as_array().unwrap().last().unwrap();
            match last["content"].as_str().unwrap_or_default() {
                text if text == parent_prompt => {
                    call_tool("search", "tool_search", json!({"query":"agent"}))
                }
                "First review step" => {
                    first_step.lock().unwrap().recv().unwrap();
                    completion(json!({"content":"First step done"}))
                }
                "Continue the review" => completion(json!({"content":"Forked review done"})),
                _ if last["tool_call_id"] == "search" => call_tool(
                    "delegate",
                    "tool_call",
                    json!({"name":"agent", "arguments":{
                        "chain": [
                            {"agent":"explorer", "isolation":"direct", "task":"First review step"},
                            {"agent":"explorer", "isolation":"direct", "task":"Continue the review", "context":"fork"}
                        ]
                    }}),
                ),
                _ if last["tool_call_id"] == "delegate" => {
                    call_tool("read", "read", json!({"path":"notes.txt"}))
                }
                _ => completion(json!({"content":"Parent done"})),
            }
        });
        config.request_options.http_transport = Some(transport.clone());
        let mut session = AgentSession::new(config)?;
        let mut read_finished = false;
        session
            .prompt(parent_prompt.into(), &mut |event| {
                if matches!(event, AgentEvent::ToolCallEnd { name, content, .. }
                    if name == "read" && content.contains("parent read result"))
                {
                    read_finished = true;
                }
                Ok(())
            })
            .await?;
        assert!(read_finished, "parent did not finish its next tool");
        release.send(())?;
        let manager = &session.background_subagents;
        let run = manager.runs().pop().context("missing background chain")?;
        let finished = manager
            .wait(&run.task_id, &CancellationToken::new(), None)
            .await?
            .context("missing chain result")?;
        assert_eq!(
            finished.steps[1].output.as_deref(),
            Some("Forked review done")
        );
        let child_messages = transport
            .requests()
            .iter()
            .filter_map(|request| serde_json::from_slice::<Value>(request.body.as_deref()?).ok())
            .map(|body| body["messages"].clone())
            .find(|messages| {
                messages.as_array().unwrap().last().unwrap()["content"] == "Continue the review"
            })
            .context("missing forked child request")?;
        assert!(
            child_messages.as_array().unwrap().iter().any(|message| {
                message["role"] == "user" && message["content"] == parent_prompt
            }),
            "forked child lost the conversation from its launch"
        );
        Ok(())
    }

    // A headless run has no later turn in which a background agent could
    // report, and an agent's changes are lost to a parent that forgets them.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_run_ends_only_after_its_agents_reported_and_their_changes_came_up() -> Result<()> {
        const OPEN_CHANGES: &str = "Subagent changes that are not integrated";
        fn last_message(body: &Value) -> &Value {
            body["messages"].as_array().unwrap().last().unwrap()
        }

        let build = std::env::current_exe()?;
        let target = build.parent().unwrap().parent().unwrap();
        if dunce::canonicalize(target)?.starts_with(dunce::canonicalize(std::env::temp_dir())?) {
            eprintln!("skipped: the build's target folder is in the temporary folder");
            return Ok(());
        }
        for integrates in [true, false] {
            let directory = tempfile::tempdir_in(target)?;
            let repo = directory.path().join("repo");
            std::fs::create_dir_all(&repo)?;
            let repo = dunce::canonicalize(&repo)?;
            let git = |args: &[&str]| -> Result<String> {
                let output = std::process::Command::new("git")
                    .current_dir(&repo)
                    .args(["-c", "user.name=Test", "-c", "user.email=test@localhost"])
                    .args(["-c", "commit.gpgsign=false"])
                    .args(args)
                    .output()?;
                anyhow::ensure!(output.status.success(), "git {args:?} failed");
                Ok(String::from_utf8(output.stdout)?)
            };
            git(&["init", "--quiet"])?;
            std::fs::write(repo.join("seed.txt"), "seed\n")?;
            git(&["add", "seed.txt"])?;
            git(&["commit", "--quiet", "--message", "base"])?;

            let mut config = run_config(&repo);
            config.provider = "groq".parse()?;
            config.api = Some(ProviderApi::OpenAiCompletions);
            config.permission_preset = Some(PermissionPreset::FullAccess);
            config.agent_user_dir = directory.path().join("data/agents");
            let transport = MockTransport::with_handler(move |request| {
                let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
                let last = last_message(&body);
                match last["tool_call_id"].as_str() {
                    Some("search") => {
                        return call_tool(
                            "delegate",
                            "tool_call",
                            json!({"name": "agent", "arguments": {"agent": "worker", "isolation": "worktree", "task": "write the file"}}),
                        );
                    }
                    Some("write") => return completion(json!({"content": "child report"})),
                    Some("settle") => return completion(json!({"content": "integrated"})),
                    Some(_) => return completion(json!({"content": "delegated"})),
                    None => {}
                }
                match last["content"].as_str().unwrap_or_default() {
                    "delegate" => call_tool(
                        "search",
                        "tool_search",
                        json!({"query": "select:agent,agent_workspaces"}),
                    ),
                    "write the file" => call_tool(
                        "write",
                        "write",
                        json!({"path": "work.txt", "content": "work\n"}),
                    ),
                    text if integrates && text.contains(OPEN_CHANGES) => {
                        let (_, open) = text.split_once(OPEN_CHANGES).unwrap();
                        let (_, listed) = open.split_once("\n- ").unwrap();
                        let (task, _) = listed.split_once(' ').unwrap();
                        call_tool(
                            "settle",
                            "tool_call",
                            json!({"name": "agent_workspaces", "arguments": {"action": "integrate", "task": task}}),
                        )
                    }
                    _ => completion(json!({"content": "left for the user"})),
                }
            });
            config.request_options.http_transport = Some(transport.clone());
            let mut session = AgentSession::create(config, SessionStore::project(&repo))?;
            session.wait_for_background_agents(std::time::Duration::from_secs(120));

            session.prompt("delegate".into(), &mut |_| Ok(())).await?;
            session
                .prompt("anything else?".into(), &mut |_| Ok(()))
                .await?;

            assert_eq!(session.background_subagents.active_count(), 0);
            let follow_ups = transport
                .requests()
                .iter()
                .filter_map(|request| {
                    serde_json::from_slice::<Value>(request.body.as_deref()?).ok()
                })
                .filter_map(|body| Some(last_message(&body)["content"].as_str()?.to_owned()))
                .filter(|text| text.contains(OPEN_CHANGES))
                .collect::<Vec<_>>();
            assert_eq!(follow_ups.len(), 1, "one reminder: {follow_ups:#?}");
            assert!(
                follow_ups[0].contains("child report") && follow_ups[0].contains("work.txt"),
                "{}",
                follow_ups[0]
            );
            assert_eq!(repo.join("work.txt").exists(), integrates);
            let branches = git(&["branch", "--list", "vanora/subagent/*"])?;
            assert_eq!(branches.is_empty(), integrates, "{branches}");
        }
        Ok(())
    }

    // Unlike an explicit retry, reopening must recover only the interrupted
    // lane of a mixed batch and tell the parent before it can take over.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reopening_recovers_only_interrupted_background_subagents() -> Result<()> {
        use crate::runtime::subagent_runtime::BackgroundSubagentStatus as Status;
        let dir = tempfile::tempdir()?;
        let store = SessionStore::project(dir.path());
        let mut config = run_config(dir.path());
        config.provider = "groq".parse()?;
        config.api = Some(ProviderApi::OpenAiCompletions);
        config.permission_preset = Some(PermissionPreset::FullAccess);
        let ready = Arc::new(tokio::sync::Notify::new());
        let signal = ready.clone();
        config.request_options.http_transport = Some(MockTransport::with_handler(move |request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let last = body["messages"].as_array().unwrap().last().unwrap();
            match last["content"].as_str().unwrap_or_default() {
                "delegate" => call_tool("search", "tool_search", json!({"query":"agent"})),
                "finish lane" => completion(json!({"content":"finished"})),
                "stop lane" => MockResponse::stalled(200),
                "recover lane" => {
                    signal.notify_one();
                    MockResponse::stalled(200)
                }
                _ if last["tool_call_id"] == "search" => call_tool(
                    "batch",
                    "tool_call",
                    json!({"name":"agent", "arguments":{
                        "tasks": [
                            {"agent":"explorer", "task":"finish lane", "isolation":"direct"},
                            {"agent":"explorer", "task":"stop lane", "isolation":"direct"},
                            {"agent":"worker", "task":"recover lane", "isolation":"direct"}
                        ]
                    }}),
                ),
                _ => completion(json!({"content":"delegated"})),
            }
        }));
        let mut session = AgentSession::create(config.clone(), store.clone())?;
        let id = session.session_id().unwrap();
        session.queue_handle().enable_background_input();
        session.prompt("delegate".into(), &mut |_| Ok(())).await?;
        let manager = session.background_subagents.clone();
        let batch = manager.runs().pop().expect("background batch").task_id;
        let token = CancellationToken::new();
        ready.notified().await;
        manager.wait(&format!("{batch}/1"), &token, None).await?;
        manager.cancel(&format!("{batch}/2"))?;
        drop(session);
        let stopped = manager.wait(&batch, &token, None).await?.unwrap();
        assert_eq!(stopped.status, Status::Interrupted);
        let transport = MockTransport::with_handler(|_| completion(json!({"content":"recovered"})));
        config.request_options.http_transport = Some(transport.clone());
        let child = format!("{batch}/3");
        // Another session claims the shared checkout after this window opens.
        let mut busy = AgentSession::resume(config.clone(), store.clone(), id)?;
        busy.queue_handle().enable_background_input();
        let other = AgentSession::create(config.clone(), store.clone())?;
        let assignment = crate::runtime::subagent_request::parse_subagent_invocation(&json!({
            "agent":"worker", "task":"other writer", "isolation":"direct"
        }))?;
        let writer = other.background_subagents.begin_run(
            crate::runtime::subagent_runtime::BackgroundSubagentStart::from_invocation(
                &assignment.invocation,
                Some(other.session_id().unwrap().to_string()),
            ),
            true,
        )?;
        busy.prompt("check status".into(), &mut |_| Ok(())).await?;
        assert_eq!(
            busy.subagent_control().snapshot(&child)?.status,
            Status::Interrupted
        );
        assert!(
            transport.request_body(0)["messages"]
                .to_string()
                .contains(&child)
        );
        writer.run.settle(Status::Completed, None, None);
        drop(busy);
        let mut reopened = AgentSession::resume(config.clone(), store.clone(), id)?;
        let stale = AgentSession::resume(config, store, id)?;
        reopened.queue_handle().enable_background_input();
        reopened.prompt("continue".into(), &mut |_| Ok(())).await?;
        let control = reopened.subagent_control();
        assert_eq!(
            control.snapshot(&format!("{batch}/1"))?.output.as_deref(),
            Some("finished")
        );
        assert_eq!(
            control.snapshot(&format!("{batch}/2"))?.status,
            Status::Cancelled
        );
        let result = reopened
            .background_subagents
            .wait(&child, &token, None)
            .await?
            .unwrap();
        assert_eq!(result.status, Status::Completed);
        assert!(transport.requests().iter().any(|request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let messages = body["messages"].as_array().unwrap();
            messages
                .iter()
                .skip_while(|m| m["content"] != "continue")
                .any(|m| m.to_string().contains(&child))
        }));
        assert!(
            stale
                .background_subagents
                .begin_resumed_foreground_run(&child, false, &token)
                .is_err()
        );
        Ok(())
    }

    // Reading a completed run can happen any number of times. Only its original
    // generation belongs in the parent session's usage, including after resume.
    #[tokio::test]
    async fn delegated_usage_is_recorded_once_in_the_parent_session() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = SessionStore::project(dir.path());
        let mut config = run_config(dir.path());
        config.provider = "groq".parse()?;
        config.api = Some(ProviderApi::OpenAiCompletions);
        config.permission_preset = Some(PermissionPreset::FullAccess);
        let reply = json!({"id":"child","object":"chat.completion.chunk","model":"gpt-4o-mini",
            "choices":[{"index":0,"delta":{"content":"result"},"finish_reason":"stop"}],
            "usage":{"prompt_tokens":80,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":60}}});
        config.request_options.http_transport = Some(MockTransport::with_handler(move |request| {
            let body: Value = serde_json::from_slice(request.body.as_deref().unwrap()).unwrap();
            let last = body["messages"].as_array().unwrap().last().unwrap();
            match last["content"].as_str() {
                Some("delegate") => call_tool("search", "tool_search", json!({"query":"agent"})),
                Some("report") => {
                    MockResponse::new(200, format!("data: {reply}\n\ndata: [DONE]\n\n"))
                }
                _ if last["tool_call_id"] == "search" => call_tool(
                    "delegate",
                    "tool_call",
                    json!({"name":"agent","arguments":{"agent":"explorer", "task":"report", "isolation":"direct"}}),
                ),
                _ => completion(json!({"content":"done"})),
            }
        }));
        let mut session = AgentSession::create(config.clone(), store.clone())?;
        let id = session.session_id().unwrap();
        session
            .prompt("delegate".into(), &mut |event| {
                if let AgentEvent::ToolCallEnd {
                    is_error, content, ..
                } = event
                {
                    assert!(!is_error, "{content}");
                }
                Ok(())
            })
            .await?;
        let task = session.subagent_runs().pop().expect("delegated run");
        let task = session
            .background_subagents
            .wait(&task.task_id, &CancellationToken::new(), None)
            .await?
            .context("missing delegated result")?;
        assert_eq!(task.steps[0].output.as_deref(), Some("result"));
        assert_eq!(task.steps[0].tokens, 27);
        assert_eq!(task.steps[0].cache.prompt, 80);
        assert_eq!(task.steps[0].cache.read, 60);
        assert!(task.steps[0].cache.known_read);
        assert_eq!(task.steps[0].context_tokens, 80);
        let stats = session.session_stats();
        assert_eq!(stats.tokens.total, 87);
        assert_eq!(stats.cost, task.steps[0].cost);
        assert_eq!(stats.cache_by_source["subagent"].read, 60);
        assert_eq!(stats.cache_by_model["groq/gpt-4o-mini"].prompt, 80);
        assert_eq!(stats.last_cache_hit_rate, None);
        drop(session);
        let resumed = AgentSession::resume(config, store, id)?;
        assert_eq!(resumed.session_stats().tokens, stats.tokens);
        Ok(())
    }

    #[test]
    fn cache_totals_separate_a_reported_zero_from_an_unreported_count() {
        for (usages, expected, covered) in [
            (vec![json!({"input": 100, "cacheRead": 0})], Some(0), 100),
            (
                vec![json!({"input": 100, "cacheRead": 0, "cacheReadUnreported": true})],
                None,
                0,
            ),
            (
                vec![
                    json!({"input": 100}),
                    json!({"input_tokens": 10, "cache_read_tokens": 30}),
                ],
                Some(30),
                40,
            ),
        ] {
            let entries = usages
                .into_iter()
                .map(|usage| SessionEntry {
                    id: EntryId::new(),
                    parent_id: None,
                    created_at_ms: 0,
                    kind: "message".to_owned(),
                    data: json!({
                        "type": "assistant",
                        "payload": {"text": "", "tool_calls": [], "usage": usage}
                    }),
                })
                .collect::<Vec<_>>();
            let stats = compute_session_stats(
                &SessionSnapshot {
                    id: SessionId::new(),
                    created_at_ms: 0,
                    metadata: SessionMetadata::empty(),
                    entries,
                    active_leaf: None,
                },
                None,
            );
            assert_eq!(
                stats.cache_read_known().then_some(stats.tokens.cache_read),
                expected
            );
            assert_eq!(stats.cache_by_source["assistant"].reported_prompt, covered);
            // Every prompt token counts whether the cache served it or the input paid for it.
            assert_eq!(
                stats.tokens.total,
                stats.tokens.output + stats.tokens.prompt(),
                "{stats:?}"
            );
        }
    }

    #[test]
    fn cache_usage_is_grouped_per_model_while_the_session_totals_stay_flat() {
        let assistant = |parent_id: Option<EntryId>, usage: serde_json::Value| SessionEntry {
            id: EntryId::new(),
            parent_id,
            created_at_ms: 0,
            kind: "message".to_owned(),
            data: json!({
                "type": "assistant",
                "payload": {"text": "", "tool_calls": [], "usage": usage}
            }),
        };
        let first = assistant(
            None,
            json!({"input_tokens": 100, "cache_read_tokens": 300, "cache_write_tokens": 50}),
        );
        let switch = SessionEntry {
            id: EntryId::new(),
            parent_id: Some(first.id),
            created_at_ms: 0,
            kind: "model_change".to_owned(),
            data: json!({"provider": "openai", "modelId": "gpt-5"}),
        };
        let switch_id = Some(switch.id);
        let stats = compute_session_stats(
            &SessionSnapshot {
                id: SessionId::new(),
                created_at_ms: 0,
                metadata: SessionMetadata::new(
                    json!({"provider": "anthropic", "model": "claude-x"}),
                ),
                entries: vec![
                    first,
                    switch,
                    // A counted miss under the model the change switched to.
                    assistant(
                        switch_id,
                        json!({"input_tokens": 200, "cacheRead": 0, "cacheWrite": 700}),
                    ),
                ],
                active_leaf: None,
            },
            None,
        );

        let claude = stats.cache_by_model.get("anthropic/claude-x").unwrap();
        assert_eq!(
            (
                claude.read,
                claude.write,
                claude.known_read,
                claude.known_write
            ),
            (300, 50, true, true)
        );
        let gpt = stats.cache_by_model.get("openai/gpt-5").unwrap();
        assert_eq!(
            (gpt.read, gpt.write, gpt.known_read, gpt.known_write),
            (0, 700, true, true)
        );
        // The session's own totals stay flat across the labels.
        assert_eq!(
            (stats.tokens.cache_read, stats.tokens.cache_write),
            (300, 750)
        );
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
            // 400 tokens written in the 4 s after its first token (legacy format without writingMs).
            assistant(
                json!({"input_tokens": 200, "output_tokens": 400, "cache_read_tokens": 800}),
                json!({"durationMs": 5_000, "firstTokenMs": 1_000}),
            ),
            // Explicit writing window overrides total duration (e.g. excludes compaction tail).
            assistant(
                json!({"input_tokens": 200, "output_tokens": 1_080, "cache_read_tokens": 800}),
                json!({
                    "durationMs": 20_000,
                    "firstTokenMs": 1_500,
                    "writingMs": 800,
                    "writingTokens": 80,
                }),
            ),
            // Untimed single-chunk response (`writingMs: 0`) updates TTFT without falling back to
            // `durationMs - firstTokenMs`.
            assistant(
                json!({"input_tokens": 200, "output_tokens": 1_500, "cache_read_tokens": 800}),
                json!({
                    "durationMs": 9_750,
                    "firstTokenMs": 9_500,
                    "writingMs": 0,
                    "writingTokens": 0,
                }),
            ),
            // A failed turn with partial usage and duration must not overwrite TTFT or speed.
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
                        "stop_reason": "error",
                        "usage": {"input_tokens": 200, "output_tokens": 20, "cache_read_tokens": 800},
                        "replay": {"stopReason": "error", "durationMs": 30_000, "firstTokenMs": 50}
                    }
                }),
            },
            // A failed request reported no usage: the rate and speed above stand.
            assistant(json!(null), json!({"durationMs": 300})),
        ];
        let snapshot = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            entries: entries.clone(),
            active_leaf: None,
        };

        let stats = compute_session_stats(&snapshot, None);

        assert_eq!(stats.last_cache_hit_rate, Some(80.0));
        assert_eq!(stats.token_speed.last, Some(100.0));
        assert_eq!(stats.token_speed.last_first_token_ms, Some(9_500));
        assert_eq!(stats.token_speed.responses, 3);
        assert_eq!(stats.token_speed.tokens, 780);
        assert!((stats.token_speed.seconds - 14.8).abs() < 1e-9);

        // Verify the byte-offset transcript indexer computes identical token_speed stats.
        let dir = tempfile::tempdir().expect("tempdir");
        let store = SessionStore::from_data_dir(dir.path());
        let created = store.create(SessionMetadata::empty()).expect("session");
        for entry in &entries {
            store
                .append(created.id, &entry.kind, entry.data.clone())
                .expect("append entry");
        }
        let indexed = store.load_index(created.id).expect("load index");
        assert_eq!(indexed.stats.token_speed, stats.token_speed);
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

        // Without a model label every costed kind lands in `unknown`, and usage
        // without a reported cost opens no bucket at all.
        let unlabeled = SessionSnapshot {
            id: SessionId::new(),
            created_at_ms: 0,
            metadata: SessionMetadata::empty(),
            entries: vec![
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
            ],
            active_leaf: None,
        };

        let stats = compute_session_stats(&unlabeled, None);

        assert_eq!(stats.cost, 0.4);
        assert_eq!(stats.cost_by_model.len(), 1);
        assert_eq!(stats.cost_by_model.get("unknown").copied(), Some(0.4));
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
    fn user_at_entries_are_fork_messages() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = SessionStore::project(directory.path());
        let session = AgentSession::create(run_config(directory.path()), store.clone())?;
        session.persist_pending_for_test()?;
        let entry = store.append(
            session.session_id().expect("saved session ID"),
            "message",
            json!({
                "type": "user_at",
                "payload": {"text": "fork this", "timestamp": 7}
            }),
        )?;

        let messages = session
            .session_read_handle()
            .context("saved session exposes a read handle")?
            .load_fork_messages()?;

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["entryId"], entry.id.to_string());
        assert_eq!(messages[0]["text"], "fork this");
        Ok(())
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

        // Switching away from a persistent-capable model falls back to the
        // target model's default thinking level (configured default or medium),
        // rather than clamping persistent down to max.
        let mut persistent_config = run_config(directory.path());
        persistent_config.model = "gpt-6.3-astra".to_owned();
        persistent_config.api_key_override = Some("test-key".to_owned());
        persistent_config.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Persistent);
        let mut persistent_session = AgentSession::new(persistent_config.clone()).unwrap();
        assert_eq!(
            persistent_session.thinking_selection(),
            ThinkingSelection::Level(ThinkingLevel::Persistent)
        );
        persistent_session
            .set_model("openai", "gpt-5.4")
            .await
            .unwrap();
        assert_eq!(
            persistent_session.thinking_selection(),
            ThinkingSelection::Level(ThinkingLevel::Medium)
        );

        let mut model_with_default =
            model_catalog::find_model("openai", "gpt-5.4").expect("gpt-5.4 in catalog");
        model_with_default
            .extra
            .insert("defaultThinkingLevel".to_owned(), json!("xhigh"));
        assert_eq!(
            model_with_default.declared_default_thinking_selection(),
            Some(ThinkingSelection::Level(ThinkingLevel::Xhigh))
        );
        assert_eq!(
            model_selection::normalized_thinking_selection(
                ThinkingSelection::Level(ThinkingLevel::Persistent),
                Some(&model_with_default),
            ),
            ThinkingSelection::Level(ThinkingLevel::Xhigh)
        );

        std::fs::create_dir_all(directory.path().join(".vanora")).unwrap();
        std::fs::write(
            directory.path().join(".vanora/settings.json"),
            r#"{"defaultThinkingLevel":"high"}"#,
        )
        .unwrap();
        let mut custom_default_session = AgentSession::new(persistent_config).unwrap();
        custom_default_session
            .set_model("openai", "gpt-5.4")
            .await
            .unwrap();
        assert_eq!(
            custom_default_session.thinking_selection(),
            ThinkingSelection::Level(ThinkingLevel::High)
        );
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
    fn pending_fast_switch_checks_the_provider_and_model() {
        for (provider, model, supported) in [
            ("openai", "gpt-6.2-sol", true),
            ("openai", "gpt-4o-mini", false),
            ("github-copilot", "gpt-6.2-sol", false),
        ] {
            let pending = PendingSwitchHandle::default();
            let result = pending.request_model_with_speed(provider, model, ModelSpeed::Fast);
            if supported {
                assert_eq!(result.unwrap()["modelSpeed"], "fast");
            } else {
                assert!(result.is_err(), "{provider}/{model}");
                assert!(!pending.has_pending(), "a rejected switch stays unqueued");
            }
        }
    }

    #[test]
    fn pending_switch_keeps_an_idle_session_from_being_reopened() {
        let directory = tempfile::tempdir().unwrap();
        let session = AgentSession::new(run_config(directory.path())).unwrap();
        assert!(!session.has_nonpersistent_runtime_state());

        let pending = session.pending_switch_handle();
        pending.request_thinking(ThinkingSelection::Off).unwrap();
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

        // Switching via `/new` releases the member's in_progress task; the conversation it was
        // stays in the team it belonged to.
        session.new_session(None).unwrap();
        assert!(!session.has_nonpersistent_runtime_state());
        let tasks = crate::runtime::team::list_tasks(&root).unwrap();
        assert_eq!(tasks[0].status, "pending");
        assert_eq!(tasks[0].owner, None);
        assert!(
            crate::runtime::team::list(&root)
                .unwrap()
                .iter()
                .any(|member| member.id == session_id),
            "the conversation that joined the team keeps its membership"
        );
    }

    #[test]
    fn reopening_a_session_returns_it_to_the_team_it_belonged_to() {
        let directory = tempfile::tempdir().unwrap();
        let store = SessionStore::project(directory.path());
        let config = run_config(directory.path());
        let id = SessionId::new();
        let session = AgentSession::create_with_id(config.clone(), store.clone(), id).unwrap();
        session.persist_pending_for_test().unwrap();
        session.join_team(Some("standby-crew")).unwrap();
        assert_eq!(
            session.team_snapshot().team.as_deref(),
            Some("standby-crew")
        );
        drop(session);

        // The session is closed; its place in the team is kept.
        let reopened = AgentSession::resume(config.clone(), store.clone(), id).unwrap();
        assert_eq!(
            reopened.team_snapshot().team.as_deref(),
            Some("standby-crew")
        );
        assert!(reopened.has_nonpersistent_runtime_state());

        // Leaving on purpose ends it: a later reopen reads as in no team.
        reopened.leave_team().unwrap();
        drop(reopened);
        let alone = AgentSession::resume(config, store, id).unwrap();
        assert_eq!(alone.team_snapshot().team, None);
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

    // Account catalogs can include models that the process-wide picker does not know about.
    #[tokio::test]
    async fn thinking_follows_the_request_model_across_restart_and_changes() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = SessionStore::project(directory.path());
        let mut config = run_config(directory.path());
        let mut model = model_catalog::find_model("openai", "gpt-6.3-astra").unwrap();
        model.id = "account-only-model".into();
        config.model = model.id.clone();
        config.provider = ProviderKind::with_runtime(
            provider::provider_spec("openai"),
            provider::ConfiguredProviderRuntime {
                id: model.provider.clone(),
                name: None,
                base_url: None,
                api_key: None,
                api: None,
                headers: Default::default(),
                auth_header: false,
                models: vec![model],
            },
        );
        let max = ThinkingSelection::Level(ThinkingLevel::Max);
        config.thinking_selection = max;
        let session = AgentSession::create(config.clone(), store.clone())?;
        session.persist_pending_for_test()?;
        let id = session.session_id().unwrap();
        drop(session);

        config.thinking_selection = ThinkingSelection::Unspecified;
        let mut resumed = AgentSession::resume(config, store, id)?;
        assert_eq!(resumed.thinking_selection(), max);
        assert_eq!(resumed.cycle_thinking_level()?.as_deref(), Some("low"));
        let pending = resumed.pending_switch_handle();
        pending.request_thinking(max)?;
        apply_pending(&mut resumed, &pending).await;
        assert_eq!(resumed.thinking_selection(), max);
        Ok(())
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
            .request_thinking(ThinkingSelection::Level(ThinkingLevel::High))
            .unwrap();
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

    #[test]
    fn late_title_usage_follows_the_saved_session_when_its_tab_changes() {
        // The pending charge appends from a blocking worker. With a single worker the
        // test's own blocking job can only run once that append finished, which makes
        // the retried write observable without waiting on the wall clock; paused time
        // resolves the retry delay.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .start_paused(true)
            .build()
            .unwrap();
        runtime.block_on(async {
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
            let output = || {
                compute_session_stats(&store.load(id).unwrap(), Some(id))
                    .tokens
                    .output
            };

            // The tab that still holds the session writer keeps the charge out until
            // it closes; the pending charge then retries on its own delay.
            let writer = store.try_session_writer(id).unwrap();
            drop(usage);
            drop(writer);
            for _ in 0..8 {
                if output() == 8 {
                    break;
                }
                tokio::time::advance(std::time::Duration::from_millis(250)).await;
                tokio::task::spawn_blocking(|| ()).await.unwrap();
                tokio::task::yield_now().await;
            }
            assert_eq!(output(), 8);
            assert_eq!(session.session_stats().tokens.output, 0);
        });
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

        let read_only = PermissionPreset::ReadOnly.axes();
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

    #[cfg(unix)]
    #[tokio::test]
    async fn active_goal_and_open_checklist_wait_for_watched_background_bash() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let store = SessionStore::from_data_dir(directory.path().join("data"));
        let (config, transport) = tool_config(
            directory.path(),
            ToolExecutionMode::Sequential,
            vec![
                call_tool(
                    "start-bash",
                    "bash",
                    json!({
                        "command": "IFS= read -r line; printf 'verified:%s' \"$line\"",
                        "yieldMs": 250
                    }),
                ),
                completion(json!({"content": "Waiting for background verification."})),
                completion(json!({
                    "tool_calls": [
                        {
                            "index": 0,
                            "id": "find-todo",
                            "type": "function",
                            "function": {
                                "name": "tool_search",
                                "arguments": json!({"query": "select:todo"}).to_string()
                            }
                        },
                        {
                            "index": 1,
                            "id": "complete-goal",
                            "type": "function",
                            "function": {
                                "name": "goal",
                                "arguments": json!({
                                    "action": "complete",
                                    "evidence": "background command printed verified:ok"
                                }).to_string()
                            }
                        }
                    ]
                })),
                call_tool(
                    "finish-todo",
                    "tool_call",
                    json!({
                        "name": "todo",
                        "arguments": {
                            "todos": [
                                {"title": "Apply change", "status": "completed"},
                                {"title": "Run verification", "status": "completed"}
                            ]
                        }
                    }),
                ),
                completion(json!({"content": "Verification passed."})),
            ],
        )?;
        let mut session = AgentSession::create(config, store)?;
        session.apply_goal_action(&json!({"action": "set", "objective": "Verify the fix"}))?;
        session.todos.execute(&json!({
            "todos": [
                {"title": "Apply change", "status": "completed"},
                {"title": "Run verification", "status": "in_progress"}
            ]
        }))?;
        let queue = session.queue_handle();
        queue.enable_background_input();

        let mut started_session_id = None;
        session
            .prompt("Run verification".into(), &mut |event| {
                if let AgentEvent::ToolCallEnd {
                    id,
                    details: Some(details),
                    ..
                } = event
                    && id == "start-bash"
                {
                    started_session_id = details["sessionId"].as_str().map(str::to_owned);
                }
                Ok(())
            })
            .await?;

        let session_id = started_session_id.context("expected background bash session ID")?;
        assert_eq!(
            transport.request_count(),
            2,
            "active goal and open checklist must wait for watched background bash instead of spinning"
        );
        assert!(
            session.goal_state().active().is_some(),
            "goal should remain active while waiting for background completion"
        );

        session
            .command_executor
            .write_session(&session_id, b"ok\n".to_vec())
            .await?;
        let completion = queue.next_background_input().await;
        assert!(matches!(
            completion,
            BackgroundInput::ProcessCompleted {
                session_id: ref completed_id,
                exit_code: Some(0),
                ..
            } if *completed_id == session_id
        ));

        session
            .prompt_from_background(completion, &CancellationToken::new(), &mut |_| Ok(()))
            .await?;
        assert_eq!(transport.request_count(), 5);
        assert!(
            transport.request_body(2)["messages"]
                .to_string()
                .contains("verified:ok"),
            "wakeup turn should receive background process output"
        );
        assert_eq!(
            session.goal_state().current().map(|goal| goal.status),
            Some(crate::runtime::goal::GoalStatus::Completed)
        );
        assert!(
            session
                .todo_state()
                .items()
                .iter()
                .all(|item| item.status == TodoStatus::Completed),
            "wakeup turn should settle the checklist"
        );
        Ok(())
    }

    /// A session opened with a Project reaches every Project directory with its
    /// file tools and starts shell commands with the Project's environment. This
    /// is the contract the /project frontends rely on: one conversation works
    /// across the group's directories without per-call approvals.
    #[tokio::test]
    async fn a_project_session_spans_its_directories_and_carries_their_environment() -> Result<()> {
        use crate::runtime::projects::{Project, ProjectVariable};
        use crate::runtime::tool_command::SandboxPermissions;
        use crate::runtime::tool_fs::ToolPath;

        let directory = tempfile::tempdir()?;
        let backend = directory.path().join("backend");
        let frontend = directory.path().join("frontend");
        std::fs::create_dir_all(&backend)?;
        std::fs::create_dir_all(&frontend)?;

        // Point the session's data directory at the fixture so construction
        // does not read this machine's own credentials.
        let agent_dir = directory.path().join("agent-dir");
        std::fs::create_dir_all(&agent_dir)?;
        crate::runtime::set_agent_dir_override(Some(agent_dir.clone()));
        struct ResetAgentDir;
        impl Drop for ResetAgentDir {
            fn drop(&mut self) {
                crate::runtime::set_agent_dir_override(None);
            }
        }
        let _reset = ResetAgentDir;

        let mut config = run_config(&backend);
        config.agent_user_dir = agent_dir.join("agents");
        config.project = Some(Project {
            id: "project-test".to_owned(),
            name: "work".to_owned(),
            directories: vec![backend.clone(), frontend.clone()],
            variables: vec![ProjectVariable {
                name: "PROJECT_TEST_MARKER".to_owned(),
                value: "from-project".to_owned(),
                vault: false,
            }],
        });
        let session = AgentSession::new(config)?;
        let workspace = session.tool_workspace.clone();

        // The file tools resolve a write in the other Project directory without
        // an approval: the Project's directories are working directories, not
        // per-call grants.
        let target = frontend.join("shared.txt");
        std::fs::write(&target, "before")?;
        let resolved = workspace
            .file_system
            .resolve_for_write(&workspace.root, &target.to_string_lossy())
            .await
            .map_err(|error| anyhow::anyhow!("resolve_for_write failed: {error:#}"))?;
        assert_eq!(
            std::fs::canonicalize(resolved.as_str())?,
            std::fs::canonicalize(&target)?
        );

        // A read outside the primary directory resolves too.
        let read_resolved = workspace
            .file_system
            .resolve_existing(&workspace.root, &target.to_string_lossy())
            .await
            .map_err(|error| anyhow::anyhow!("resolve_existing failed: {error:#}"))?;

        // The Project environment rides on shell commands.
        let output = session
            .command_executor
            .execute(crate::runtime::ToolCommandRequest {
                command: "printf %s \"$PROJECT_TEST_MARKER\"".to_owned(),
                working_directory: ToolPath::new(backend.to_string_lossy().into_owned()),
                timeout: None,
                sandbox_permissions: SandboxPermissions::UseDefault,
            })
            .await?;
        assert_eq!(output.exit_code, Some(0));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout),
            "from-project",
            "shell commands start with the Project's environment"
        );
        let _ = read_resolved;
        Ok(())
    }
}
