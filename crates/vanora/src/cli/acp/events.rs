//! Projection of runtime events and interactions into ACP session updates.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

use crate::protocol::ask::{AskAnswer, AskQuestion, validate_answers};
use crate::runtime::{
    AgentEvent, AssistantStreamEvent, InteractionKind, InteractionResponse, PermissionDecision,
    PlanDecision, SessionSnapshot, TodoStatus,
};
use anyhow::Result;
use serde_json::{Map, Value, json};

mod prompt;
pub(super) use prompt::{Prompt, parse_prompt};

#[derive(Clone, Copy, Default)]
pub(super) struct ClientFeatures {
    pub(super) sandbox_review: bool,
    pub(super) notices: bool,
    pub(super) compaction: bool,
    pub(super) elicitation_form: bool,
}

pub(super) struct TurnEvents {
    cwd: PathBuf,
    client: ClientFeatures,
    tools: BTreeMap<String, String>,
    turn_id: crate::runtime::SessionId,
    /// The assistant message being streamed. A run that starts by itself can
    /// follow another reply with nothing shown between them, so a client
    /// needs the ID to keep the two apart.
    message_id: crate::runtime::SessionId,
    streamed_text: bool,
    streamed_thought: bool,
    stop_reason: Option<&'static str>,
    error: Option<String>,
    compaction: Option<String>,
}

pub(super) struct TurnCompletion {
    pub(super) updates: Vec<Value>,
    pub(super) stop_reason: &'static str,
    pub(super) error: Option<String>,
}

impl TurnEvents {
    pub(super) fn new(cwd: PathBuf, client: ClientFeatures) -> Self {
        Self {
            // Editors compare these paths with the ones of their own files,
            // which never have the `\\?\` prefix that a session's folder has
            // on Windows.
            cwd: dunce::simplified(&cwd).to_path_buf(),
            client,
            tools: BTreeMap::new(),
            turn_id: crate::runtime::SessionId::new(),
            message_id: crate::runtime::SessionId::new(),
            streamed_text: false,
            streamed_thought: false,
            stop_reason: None,
            error: None,
            compaction: None,
        }
    }

    pub(super) fn map(&mut self, event: AgentEvent) -> Vec<Value> {
        match event {
            AgentEvent::AgentStart => {
                self.turn_id = crate::runtime::SessionId::new();
                self.stop_reason = None;
                self.error = None;
                self.streamed_text = false;
                self.streamed_thought = false;
            }
            AgentEvent::MessageStart { message } if message["role"] == "assistant" => {
                self.message_id = crate::runtime::SessionId::new();
                self.streamed_text = false;
                self.streamed_thought = false;
            }
            AgentEvent::TextDelta { text } if !text.is_empty() => {
                self.streamed_text = true;
                let id = self.message_id.to_string();
                return vec![message_chunk("agent_message_chunk", &text, &id)];
            }
            AgentEvent::AssistantStream {
                event: AssistantStreamEvent::ThinkingDelta { delta, .. },
            } if !delta.is_empty() => {
                self.streamed_thought = true;
                let id = self.message_id.to_string();
                return vec![message_chunk("agent_thought_chunk", &delta, &id)];
            }
            AgentEvent::MessageEnd { message } if message["role"] == "assistant" => {
                return message_chunks(&message, &self.message_id.to_string())
                    .into_iter()
                    .filter(|update| {
                        (update["sessionUpdate"] == "agent_message_chunk" && !self.streamed_text)
                            || (update["sessionUpdate"] == "agent_thought_chunk"
                                && !self.streamed_thought)
                    })
                    .collect();
            }
            AgentEvent::ToolCallStart {
                id, name, input, ..
            } => {
                let id = self.tool_id(&id);
                let declaration = tool_call(&self.cwd, &id, &name, &input);
                self.tools.insert(id, String::new());
                return vec![declaration];
            }
            AgentEvent::ToolCallOutput {
                id,
                delta,
                truncated,
            } => {
                let id = self.tool_id(&id);
                if let Some(output) = self.tools.get_mut(&id) {
                    if truncated {
                        output.clear();
                    }
                    output.push_str(&delta);
                    trim_output(output);
                    return vec![tool_update(&id, "in_progress", vec![tool_text(output)])];
                }
            }
            AgentEvent::ToolCallPreview { id, details }
                if self.tools.contains_key(&self.tool_id(&id)) =>
            {
                let id = self.tool_id(&id);
                // A patch names its files before it writes them, so the client
                // can mark every one of them as being edited right away.
                let locations = patch_locations(&self.cwd, &details);
                if !locations.is_empty() {
                    return vec![
                        json!({"sessionUpdate": "tool_call_update", "toolCallId": id,
                       "status": "in_progress", "locations": locations}),
                    ];
                }
                if let Some(path) = details.pointer("/editDiff/path").and_then(Value::as_str) {
                    return vec![
                        json!({"sessionUpdate": "tool_call_update", "toolCallId": id,
                       "status": "in_progress", "locations": [{"path": self.cwd.join(path)}]}),
                    ];
                }
            }
            AgentEvent::ToolCallEnd {
                id,
                name,
                content,
                is_error,
                details,
                ..
            } => {
                let id = self.tool_id(&id);
                let mut updates = Vec::new();
                if self.tools.remove(&id).is_none() {
                    updates.push(tool_call(&self.cwd, &id, &name, &Value::Null));
                }
                updates.push(tool_update(
                    &id,
                    if is_error { "failed" } else { "completed" },
                    tool_content(&self.cwd, &content, details.as_ref()),
                ));
                return updates;
            }
            AgentEvent::Warning { message } if self.client.notices => {
                return vec![
                    json!({"sessionUpdate": "notice", "severity": "warning", "title": "Vanora", "description": message}),
                ];
            }
            AgentEvent::ContextUsage {
                tokens,
                context_window,
            } if context_window > 0 => {
                return vec![
                    json!({"sessionUpdate": "usage_update", "used": tokens, "size": context_window}),
                ];
            }
            AgentEvent::SessionInfoChanged { name } => {
                return vec![json!({"sessionUpdate": "session_info_update", "title": name})];
            }
            AgentEvent::GoalTodoStateChanged { todos, .. } => {
                let entries = todos
                    .items()
                    .iter()
                    .map(|item| {
                        let status = match item.status {
                            TodoStatus::Pending | TodoStatus::Blocked => "pending",
                            TodoStatus::InProgress => "in_progress",
                            TodoStatus::Completed => "completed",
                        };
                        json!({"content": item.title, "status": status, "priority": "medium"})
                    })
                    .collect::<Vec<_>>();
                return vec![json!({"sessionUpdate": "plan", "entries": entries})];
            }
            AgentEvent::CompactionStart { .. } if self.client.compaction => {
                let id = crate::runtime::SessionId::new().to_string();
                let update = json!({"sessionUpdate": "compaction_update", "compactionId": id, "status": "in_progress"});
                self.compaction = Some(id);
                return vec![update];
            }
            AgentEvent::CompactionEnd {
                result,
                aborted,
                error_message,
                ..
            } if self.client.compaction => {
                if let Some(id) = self.compaction.take() {
                    let status = if aborted {
                        "cancelled"
                    } else if error_message.is_some() {
                        "failed"
                    } else {
                        "completed"
                    };
                    let mut update = json!({"sessionUpdate": "compaction_update", "compactionId": id, "status": status});
                    if let Some(summary) = result.and_then(|result| result.summary) {
                        update["summary"] = json!([text_block(&summary)]);
                    }
                    if let Some(error) = error_message {
                        update["error"] = json!(error);
                    }
                    return vec![update];
                }
            }
            AgentEvent::TurnEnd {
                stop_reason,
                error_message,
                tool_calls: 0,
                ..
            } => {
                // A failed turn can be followed by a successful retry.
                self.error = (stop_reason.as_deref() == Some("error")).then(|| {
                    error_message
                        .filter(|message| !message.is_empty())
                        .unwrap_or_else(|| "the model request failed".to_owned())
                });
                self.stop_reason = match stop_reason.as_deref() {
                    Some("length" | "max_tokens" | "max_output_tokens") => Some("max_tokens"),
                    Some("refusal" | "content_filter") => Some("refusal"),
                    Some("max_turn_requests") => Some("max_turn_requests"),
                    Some("aborted" | "cancelled") => Some("cancelled"),
                    _ => None,
                };
            }
            AgentEvent::AgentError { message } => self.error = Some(message),
            AgentEvent::AgentCancelled | AgentEvent::AgentSettled { aborted: true } => {
                self.stop_reason = Some("cancelled");
            }
            _ => {}
        }
        Vec::new()
    }

    pub(super) fn complete(&mut self, cancelled: bool) -> TurnCompletion {
        let stop = self.stop_reason.take().unwrap_or("end_turn");
        let updates = std::mem::take(&mut self.tools)
            .into_keys()
            .map(|id| tool_update(&id, "failed", Vec::new()))
            .collect();
        TurnCompletion {
            updates,
            stop_reason: if cancelled { "cancelled" } else { stop },
            error: self.error.take(),
        }
    }

    /// The updates that end a run no prompt of the client's started. No reply
    /// reports how it ended, so they also say that it failed.
    pub(super) fn settle(&mut self, error: Option<&str>) -> Vec<Value> {
        let TurnCompletion {
            mut updates,
            stop_reason,
            error: reported,
        } = self.complete(false);
        if stop_reason != "cancelled"
            && let Some(error) = reported.as_deref().or(error)
        {
            updates.push(if self.client.notices {
                json!({"sessionUpdate": "notice", "severity": "error", "title": "Vanora", "description": error})
            } else {
                message_chunk(
                    "agent_message_chunk",
                    &format!("Vanora could not continue: {error}"),
                    &crate::runtime::SessionId::new().to_string(),
                )
            });
        }
        updates
    }

    pub(super) fn interaction(
        &mut self,
        session_id: &str,
        request: &crate::protocol::InteractionRequestMessage,
    ) -> Interaction {
        let parent_id = request.tool_call_id.as_deref().map(|id| self.tool_id(id));
        let id = parent_id
            .filter(|id| self.tools.contains_key(id))
            .unwrap_or_else(|| format!("vanora-interaction-{}", request.id));
        match &request.kind {
            InteractionKind::Permission {
                tool_name,
                input,
                reason,
                prefix_rule,
                ..
            } => {
                let kind = &request.kind;
                if !self.client.sandbox_review
                    && (kind.is_resource_request() || kind.is_scoped_permission())
                {
                    return Interaction {
                        updates: Vec::new(),
                        call: None,
                    };
                }
                if kind.is_resource_request() {
                    return self.permission_interaction(
                        session_id,
                        id,
                        tool_name,
                        "Review additional sandbox access for this turn or session",
                        input,
                        vec![
                            permission_option("allow_turn", "Allow for this turn", "allow_once"),
                            permission_option(
                                "allow_resources_session",
                                "Allow for this session",
                                "allow_always",
                            ),
                            permission_option("deny", "Deny", "reject_once"),
                        ],
                        ReplyKind::ResourcePermission,
                    );
                }
                if kind.is_scoped_permission() {
                    return self.permission_interaction(
                        session_id,
                        id,
                        tool_name,
                        "Review additional access for one sandboxed command",
                        input,
                        vec![
                            permission_option("scoped-once", "Allow once", "allow_once"),
                            permission_option("deny", "Reject", "reject_once"),
                        ],
                        ReplyKind::ScopedPermission,
                    );
                }
                let session = kind.allows_session();
                let prefix = prefix_rule.as_ref().filter(|_| session);
                let mut options = vec![permission_option("once", "Allow once", "allow_once")];
                if session {
                    options.push(permission_option(
                        "session",
                        "Allow for this session",
                        "allow_always",
                    ));
                }
                if let Some(prefix) = prefix {
                    options.push(permission_option(
                        "prefix",
                        &format!("Allow prefix for this session: {}", prefix.join(" ")),
                        "allow_always",
                    ));
                }
                options.push(permission_option("deny", "Reject", "reject_once"));
                let title = reason.as_deref().unwrap_or(tool_name);
                self.permission_interaction(
                    session_id,
                    id,
                    tool_name,
                    title,
                    input,
                    options,
                    ReplyKind::Permission {
                        session,
                        prefix: prefix.is_some(),
                    },
                )
            }
            InteractionKind::PlanApproval { plan } => {
                let options = vec![
                    permission_option("execute", "Execute plan", "allow_once"),
                    permission_option("continue", "Keep planning", "reject_once"),
                    permission_option("deny", "Reject plan", "reject_once"),
                ];
                self.permission_interaction(
                    session_id,
                    id,
                    "exit_plan_mode",
                    plan,
                    &Value::Null,
                    options,
                    ReplyKind::Plan,
                )
            }
            InteractionKind::Question { .. } if self.client.elicitation_form => {
                let questions = request
                    .kind
                    .questions()
                    .expect("question interaction has questions");
                let mut properties = Map::new();
                let mut required = Vec::new();
                for (index, question) in questions.iter().enumerate() {
                    let key = format!("answer{index}");
                    let labels = question.labels();
                    let title = question.header.as_deref().unwrap_or(&question.question);
                    let mut field = if labels.is_empty() {
                        json!({"type": "string"})
                    } else if question.multi_select {
                        json!({"type": "array", "minItems": 1, "items": {"type": "string", "enum": labels}})
                    } else {
                        json!({"type": "string", "enum": labels})
                    };
                    field["title"] = json!(title);
                    field["description"] = json!(question.question);
                    properties.insert(key.clone(), field);
                    required.push(key);
                }
                let mut params = json!({"sessionId": session_id, "mode": "form", "message": "Vanora needs your input", "requestedSchema": {
                    "type": "object", "properties": properties, "required": required
                }});
                if self.tools.contains_key(&id) {
                    params["toolCallId"] = json!(id);
                }
                Interaction {
                    updates: Vec::new(),
                    call: Some(InteractionCall {
                        method: "elicitation/create",
                        params,
                        reply: ReplyKind::Question(questions.into_owned()),
                        synthetic: None,
                    }),
                }
            }
            InteractionKind::Question { question, .. } => Interaction {
                updates: vec![message_chunk(
                    "agent_message_chunk",
                    question,
                    &format!("vanora-interaction-{}", request.id),
                )],
                call: None,
            },
            _ => Interaction {
                updates: Vec::new(),
                call: None,
            },
        }
    }

    fn tool_id(&self, provider_id: &str) -> String {
        format!("{}:{provider_id}", self.turn_id)
    }

    #[allow(clippy::too_many_arguments)]
    fn permission_interaction(
        &self,
        session_id: &str,
        id: String,
        tool: &str,
        title: &str,
        input: &Value,
        options: Vec<Value>,
        reply: ReplyKind,
    ) -> Interaction {
        let synthetic = !self.tools.contains_key(&id);
        let mut declaration = tool_call(&self.cwd, &id, tool, input);
        let description = if title.is_empty() { tool } else { title };
        let mut summary = description.to_owned();
        let sandbox_review = matches!(
            reply,
            ReplyKind::ScopedPermission | ReplyKind::ResourcePermission
        );
        if sandbox_review {
            declaration["rawInput"] = input.clone();
            declaration["title"] = json!(description);
            summary.push_str("\n\n");
            summary.push_str(&serde_json::to_string_pretty(input).expect("JSON permission input"));
        } else if let Some(command) = input["command"].as_str() {
            summary.push_str("\n\n");
            summary.push_str(command);
        } else if let Some(servers) = input.get("servers")
            && let Ok(servers) = serde_json::to_string_pretty(servers)
        {
            // Core constructs this review projection with names instead of
            // environment and header values.
            summary.push_str("\n\n");
            summary.push_str(&servers);
        }
        if !sandbox_review {
            trim_output(&mut summary);
        }
        declaration["content"] = json!([tool_text(&summary)]);
        if matches!(reply, ReplyKind::Plan) {
            declaration["title"] = json!("Review plan");
        }
        let mut tool_call = declaration.clone();
        tool_call
            .as_object_mut()
            .expect("tool declaration is an object")
            .remove("sessionUpdate");
        Interaction {
            updates: if synthetic {
                vec![declaration]
            } else {
                Vec::new()
            },
            call: Some(InteractionCall {
                method: "session/request_permission",
                params: json!({"sessionId": session_id, "toolCall": tool_call, "options": options}),
                reply,
                synthetic: synthetic.then_some(id),
            }),
        }
    }
}

pub(super) struct Interaction {
    pub(super) updates: Vec<Value>,
    pub(super) call: Option<InteractionCall>,
}

pub(super) struct InteractionCall {
    pub(super) method: &'static str,
    pub(super) params: Value,
    reply: ReplyKind,
    synthetic: Option<String>,
}

enum ReplyKind {
    Permission { session: bool, prefix: bool },
    ScopedPermission,
    ResourcePermission,
    Plan,
    Question(Vec<AskQuestion>),
}

impl InteractionCall {
    /// What the editor's `response` tells the Core. Anything but a decision
    /// it offered denies an approval, and dismisses a question.
    pub(super) fn resolve(&self, response: Option<&Value>) -> InteractionResponse {
        let selected = response.and_then(|response| {
            (response["outcome"]["outcome"] == "selected")
                .then(|| response["outcome"]["optionId"].as_str())
                .flatten()
        });
        match &self.reply {
            ReplyKind::ScopedPermission => InteractionResponse::Permission(match selected {
                Some("scoped-once") => PermissionDecision::AllowScopedOnce,
                _ => PermissionDecision::Deny,
            }),
            ReplyKind::ResourcePermission => InteractionResponse::Permission(match selected {
                Some("allow_turn") => PermissionDecision::AllowTurn,
                Some("allow_resources_session") => PermissionDecision::AllowResourcesSession,
                _ => PermissionDecision::Deny,
            }),
            ReplyKind::Permission { session, prefix } => {
                InteractionResponse::Permission(match selected {
                    Some("once") => PermissionDecision::AllowOnce,
                    Some("session") if *session => PermissionDecision::AllowSession,
                    Some("prefix") if *prefix => PermissionDecision::AllowPrefix,
                    _ => PermissionDecision::Deny,
                })
            }
            ReplyKind::Plan => InteractionResponse::Plan(match selected {
                Some("execute") => PlanDecision::Execute,
                Some("continue") => PlanDecision::KeepPlanning,
                _ => PlanDecision::Deny,
            }),
            ReplyKind::Question(questions) => InteractionResponse::Answers(
                response
                    .and_then(|response| form_answers(questions, response))
                    .unwrap_or_default(),
            ),
        }
    }

    pub(super) fn finish(&self, success: bool) -> Option<Value> {
        self.synthetic
            .as_deref()
            .map(|id| tool_update(id, if success { "completed" } else { "failed" }, Vec::new()))
    }
}

/// The answers of an accepted form, one per question. `None` if the user
/// declined it, or if an answer does not fit its question: the Core refuses
/// such a reply and keeps waiting.
fn form_answers(questions: &[AskQuestion], response: &Value) -> Option<Vec<AskAnswer>> {
    if response["action"] != "accept" {
        return None;
    }
    let content = &response["content"];
    let answers = questions
        .iter()
        .enumerate()
        .map(|(index, question)| {
            let value = &content[format!("answer{index}")];
            if question.options.is_empty() {
                value.as_str().map(AskAnswer::text)
            } else if let Some(selected) = value.as_str() {
                Some(AskAnswer::option(selected))
            } else {
                let selected = value
                    .as_array()?
                    .iter()
                    .map(|value| value.as_str().map(str::to_owned))
                    .collect::<Option<Vec<_>>>()?;
                Some(AskAnswer {
                    selected,
                    text: None,
                })
            }
        })
        .collect::<Option<Vec<_>>>()?;
    validate_answers(questions, &answers).ok()?;
    Some(answers)
}

pub(super) fn replay(
    snapshot: &SessionSnapshot,
    cwd: &Path,
    client: ClientFeatures,
) -> Result<Vec<Value>> {
    let cwd = dunce::simplified(cwd);
    let mut updates = Vec::new();
    let mut tools = BTreeMap::<String, String>::new();
    for entry in snapshot.active_branch()? {
        match entry.kind.as_str() {
            "message" => {
                let message_id = entry.id.to_string();
                let message = crate::runtime::session_message_event_value(entry)?;
                updates.extend(message_chunks(&message, &message_id));
                if message["role"] == "assistant" {
                    for block in message["content"].as_array().into_iter().flatten() {
                        if matches!(block["type"].as_str(), Some("toolCall" | "tool_call"))
                            && let (Some(id), Some(name)) =
                                (block["id"].as_str(), block["name"].as_str())
                        {
                            let tool_id = format!("{}:{id}", entry.id);
                            updates.push(tool_call(
                                cwd,
                                &tool_id,
                                name,
                                block.get("arguments").unwrap_or(&Value::Null),
                            ));
                            tools.insert(id.to_owned(), tool_id);
                        }
                    }
                } else if matches!(
                    message["role"].as_str(),
                    Some("toolResult" | "tool_result" | "tool")
                ) && let Some(id) = message["toolCallId"]
                    .as_str()
                    .or_else(|| message["tool_call_id"].as_str())
                    && let Some(tool_id) = tools.remove(id)
                {
                    let texts = message["content"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|block| block["text"].as_str())
                        .collect::<Vec<_>>();
                    let content = message["content"]
                        .as_str()
                        .map_or_else(|| texts.join("\n"), str::to_owned);
                    updates.push(tool_update(
                        &tool_id,
                        if message["isError"] == true {
                            "failed"
                        } else {
                            "completed"
                        },
                        tool_content(cwd, &content, message.get("details")),
                    ));
                }
            }
            "compaction" if client.compaction => {
                if let Some(summary) = entry.data["summary"].as_str() {
                    updates.push(
                        json!({"sessionUpdate": "compaction_update", "compactionId": entry.id,
                       "status": "completed", "summary": [text_block(summary)]}),
                    );
                }
            }
            _ => {}
        }
    }
    updates.extend(
        tools
            .into_values()
            .map(|id| tool_update(&id, "failed", Vec::new())),
    );
    Ok(updates)
}

fn message_chunks(message: &Value, id: &str) -> Vec<Value> {
    let mut updates = Vec::new();
    let update = match message["role"].as_str() {
        Some("user") => "user_message_chunk",
        Some("assistant") => "agent_message_chunk",
        _ => return updates,
    };
    if let Some(text) = message["content"].as_str().filter(|text| !text.is_empty()) {
        updates.push(message_chunk(update, text, id));
    }
    for block in message["content"].as_array().into_iter().flatten() {
        match block["type"].as_str() {
            Some("text") => {
                if let Some(text) = block["text"].as_str().filter(|text| !text.is_empty()) {
                    updates.push(message_chunk(update, text, id));
                }
            }
            Some("thinking") if update == "agent_message_chunk" => {
                if let Some(thought) = block["thinking"]
                    .as_str()
                    .or_else(|| block["text"].as_str())
                    .filter(|thought| !thought.is_empty())
                {
                    updates.push(message_chunk("agent_thought_chunk", thought, id));
                }
            }
            Some("image") if block["data"].is_string() && block["mimeType"].is_string() => {
                updates.push(json!({"sessionUpdate": update, "messageId": id, "content": {"type": "image", "data": block["data"], "mimeType": block["mimeType"]}}));
            }
            _ => {}
        }
    }
    updates
}

fn tool_call(cwd: &Path, id: &str, name: &str, input: &Value) -> Value {
    let kind = match name {
        "read" | "ls" | "ps" => "read",
        "write" | "edit" => "edit",
        "bash" | "write_stdin" | "process" => "execute",
        "find" | "grep" | "web_search" | "lsp" => "search",
        "todo" | "goal" => "think",
        "exit_plan_mode" => "switch_mode",
        _ => "other",
    };
    let mut declaration = json!({"sessionUpdate": "tool_call", "toolCallId": id, "title": name, "kind": kind, "status": "pending"});
    if let Some(path) = input["path"].as_str() {
        declaration["locations"] = json!([{"path": cwd.join(path)}]);
    }
    if name == "bash"
        && let Some(command) = input["command"].as_str()
    {
        let mut command = command.to_owned();
        trim_output(&mut command);
        declaration["title"] = json!(command);
    }
    declaration
}

fn tool_update(id: &str, status: &str, content: Vec<Value>) -> Value {
    json!({"sessionUpdate": "tool_call_update", "toolCallId": id, "status": status, "content": content})
}

fn tool_content(cwd: &Path, text: &str, details: Option<&Value>) -> Vec<Value> {
    let mut content = Vec::new();
    if let Some(details) = details {
        let patched = patch_diffs(cwd, details);
        if !patched.is_empty() {
            // A patch reports one diff per file, so a client sees the same
            // before/after documents an `edit` call gives it.
            content.extend(patched);
        } else if let (Some(path), Some(new_text)) = (
            details.pointer("/editDiff/path").and_then(Value::as_str),
            details.pointer("/editDiff/newText").and_then(Value::as_str),
        ) {
            content.push(json!({"type": "diff", "path": cwd.join(path), "oldText": details.pointer("/editDiff/oldText"), "newText": new_text}));
        } else if let Some(patch) = details.get("diff").and_then(Value::as_str) {
            let mut patch = patch.to_owned();
            trim_output(&mut patch);
            content.push(tool_text(&patch));
        }
    }
    if !text.is_empty() {
        let mut text = text.to_owned();
        trim_output(&mut text);
        content.push(tool_text(&text));
    }
    content
}

/// The files an `apply_patch` preview reports, so a client can mark them early.
fn patch_locations(cwd: &Path, details: &Value) -> Vec<Value> {
    details
        .get("files")
        .and_then(Value::as_array)
        .map(|files| {
            files
                .iter()
                .filter_map(|file| file.get("path").and_then(Value::as_str))
                .map(|path| json!({"path": cwd.join(path)}))
                .collect()
        })
        .unwrap_or_default()
}

/// The per-file diffs of an `apply_patch` result.
///
/// A file the frontend receives no before/after text for (because it was too
/// large) still appears in the result text; it just has no diff block.
fn patch_diffs(cwd: &Path, details: &Value) -> Vec<Value> {
    let Some(files) = details.get("files").and_then(Value::as_array) else {
        return Vec::new();
    };
    files
        .iter()
        .filter_map(|file| {
            let path = file.get("path").and_then(Value::as_str)?;
            let new_text = file.get("newText").and_then(Value::as_str)?;
            Some(json!({
                "type": "diff",
                "path": cwd.join(path),
                "oldText": file.get("oldText"),
                "newText": new_text,
            }))
        })
        .collect()
}

fn trim_output(output: &mut String) {
    const MAX_BYTES: usize = 64 * 1024;
    if output.len() > MAX_BYTES {
        let mut first = output.len() - MAX_BYTES;
        while !output.is_char_boundary(first) {
            first += 1;
        }
        output.drain(..first);
    }
}

fn permission_option(id: &str, name: &str, kind: &str) -> Value {
    json!({"optionId": id, "name": name, "kind": kind})
}

/// Part of the message `id`. A client starts a new message when the ID changes.
fn message_chunk(update: &str, text: &str, id: &str) -> Value {
    json!({"sessionUpdate": update, "messageId": id, "content": text_block(text)})
}

fn tool_text(text: &str) -> Value {
    json!({"type": "content", "content": text_block(text)})
}

fn text_block(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn permission_replies_are_limited_to_the_options_for_the_request() {
        for (tool, once_only, options) in [
            ("bash", true, vec!["once", "deny"]),
            (
                "request_permissions",
                false,
                vec!["allow_turn", "allow_resources_session", "deny"],
            ),
        ] {
            let input = if once_only {
                json!({"command":"echo hi"})
            } else {
                json!({
                    "justification": "Read SDK metadata",
                    "additionalPermissions":{"fileSystem":{"readRoots":["/sdk"]}},
                    "approvalScope":{"workspace":"/project"}
                })
            };
            let kind = InteractionKind::Permission {
                tool_name: tool.to_owned(),
                input: input.clone(),
                reason: None,
                prefix_rule: None,
                requested_by: None,
                owner_only: !once_only,
                once_only,
            };
            let mut events = TurnEvents::new(PathBuf::from("/project"), ClientFeatures::default());
            let request = crate::protocol::InteractionRequestMessage {
                message_type: crate::protocol::InteractionRequestType::Request,
                id: 1,
                kind,
                deferred: false,
                submission_ref: None,
                tool_call_id: None,
            };
            {
                if tool == "request_permissions" {
                    assert!(events.interaction("session", &request).call.is_none());
                    events.client.sandbox_review = true;
                }
                let call = events.interaction("session", &request).call.unwrap();
                assert_eq!(
                    call.params["options"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|option| option["optionId"].as_str().unwrap())
                        .collect::<Vec<_>>(),
                    options
                );
                let select = |id| {
                    call.resolve(Some(
                        &json!({"outcome":{"outcome":"selected", "optionId":id}}),
                    ))
                };
                if tool == "request_permissions" {
                    let tool_call = &call.params["toolCall"];
                    assert_eq!(tool_call["rawInput"], input);
                    assert!(
                        tool_call["content"][0]["content"]["text"]
                            .as_str()
                            .unwrap()
                            .contains("/sdk")
                    );
                    assert_eq!(
                        select("allow_turn"),
                        InteractionResponse::Permission(PermissionDecision::AllowTurn)
                    );
                    assert_eq!(
                        select("allow_resources_session"),
                        InteractionResponse::Permission(PermissionDecision::AllowResourcesSession)
                    );
                }
                assert_eq!(
                    select("session"),
                    InteractionResponse::Permission(PermissionDecision::Deny)
                );
            }
        }
    }

    #[test]
    fn a_patch_result_becomes_one_diff_block_per_file() {
        let details = json!({
            "files": [
                {
                    "path": "src/main.rs",
                    "action": "modified",
                    "oldText": "old\n",
                    "newText": "new\n"
                },
                { "path": "src/gone.rs", "action": "deleted", "oldText": "bye\n", "newText": "" },
                // A file whose contents were too large to report has no diff.
                { "path": "src/big.rs", "action": "modified", "diff": "+x" }
            ],
            "applyPatch": { "files": 3 }
        });
        let content = tool_content(
            Path::new("/work"),
            "Success. Updated the following files:",
            Some(&details),
        );
        let diffs = content
            .iter()
            .filter(|block| block["type"] == "diff")
            .collect::<Vec<_>>();
        assert_eq!(diffs.len(), 2, "{content:?}");
        assert_eq!(
            diffs[0]["path"],
            json!(Path::new("/work").join("src/main.rs"))
        );
        assert_eq!(diffs[0]["oldText"], json!("old\n"));
        assert_eq!(diffs[0]["newText"], json!("new\n"));
        assert_eq!(
            diffs[1]["path"],
            json!(Path::new("/work").join("src/gone.rs"))
        );
        assert_eq!(diffs[1]["newText"], json!(""));
        assert!(
            content
                .iter()
                .any(|block| block["content"]["text"] == "Success. Updated the following files:"),
            "the summary still reaches the client: {content:?}"
        );
    }

    #[test]
    fn a_patch_preview_lists_every_file_it_will_touch() {
        let details = json!({"files": [{"path": "a.rs"}, {"path": "b.rs"}]});
        let locations = patch_locations(Path::new("/work"), &details);
        assert_eq!(
            locations,
            [
                json!({"path": Path::new("/work").join("a.rs")}),
                json!({"path": Path::new("/work").join("b.rs")})
            ]
        );
    }
}
