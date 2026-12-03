//! Reference v2 WebAssembly plugin implementing `/grill-me`, `grill_record_turns`,
//! and `grill_save_results` over `vanora:plugin@2.0.0`.

use std::{
    collections::BTreeMap,
    sync::{Mutex, PoisonError},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use vanora_plugin_sdk::{
    CommandOutput, CommandSpec, EmptyConfig, ExecutionMode, HookEvent, Plugin, PluginError,
    PluginResult, Registrar, SessionCtx, ToolOutput, ToolSpec, export_plugin, host,
};

/// Maximum number of interview turns accepted in a single `grill_record_turns` call.
pub const MAX_TURNS: usize = 20;

/// Default relative path written by `grill_save_results` when no explicit `path` is supplied.
pub const DEFAULT_OUTPUT: &str = "GRILL-ME.md";

/// Allowed `decisionStatus` values for recorded turns.
pub const STATUSES: [&str; 3] = ["resolved", "open", "needs-codebase-check"];

/// Normalized Q&A turn stored in per-session state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GrillTurn {
    pub question: String,
    pub recommended_answer: String,
    pub user_answer: String,
    pub decision_status: String,
    pub notes: String,
}

/// Per-session state isolated by `SessionCtx::session_id`.
#[derive(Clone, Debug, Default)]
struct SessionState {
    plan: String,
    turns: Vec<GrillTurn>,
}

/// Interactive design stress-test interview plugin.
#[derive(Default)]
pub struct GrillMePlugin {
    sessions: Mutex<BTreeMap<String, SessionState>>,
}

impl GrillMePlugin {
    fn lock_sessions(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, SessionState>> {
        self.sessions.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn required_string(
    object: &serde_json::Map<String, Value>,
    key: &str,
    label: &str,
) -> PluginResult<String> {
    let Some(Value::String(raw)) = object.get(key) else {
        return Err(PluginError::invalid_params(format!(
            "{label} must be a non-empty string"
        )));
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PluginError::invalid_params(format!(
            "{label} must be a non-empty string"
        )));
    }
    Ok(trimmed.to_owned())
}

fn optional_string(
    object: &serde_json::Map<String, Value>,
    key: &str,
    label: &str,
) -> PluginResult<String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(Value::String(raw)) => Ok(raw.trim().to_owned()),
        Some(_) => Err(PluginError::invalid_params(format!(
            "{label} must be a string"
        ))),
    }
}

fn optional_string_list(
    object: &serde_json::Map<String, Value>,
    key: &str,
    label: &str,
) -> PluginResult<Vec<String>> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut normalized = Vec::with_capacity(items.len());
            for (index, item) in items.iter().enumerate() {
                let Value::String(text) = item else {
                    return Err(PluginError::invalid_params(format!(
                        "{label}[{index}] must be a string"
                    )));
                };
                let trimmed = text.trim();
                if !trimmed.is_empty() {
                    normalized.push(trimmed.to_owned());
                }
            }
            Ok(normalized)
        }
        Some(_) => Err(PluginError::invalid_params(format!(
            "{label} must be an array of strings"
        ))),
    }
}

fn validate_turn(value: &Value, index: usize) -> PluginResult<GrillTurn> {
    let Some(obj) = value.as_object() else {
        return Err(PluginError::invalid_params(format!(
            "turns[{index}] must be an object"
        )));
    };

    let question = required_string(obj, "question", &format!("turns[{index}].question"))?;
    let recommended_answer = required_string(
        obj,
        "recommendedAnswer",
        &format!("turns[{index}].recommendedAnswer"),
    )?;
    let decision_status = required_string(
        obj,
        "decisionStatus",
        &format!("turns[{index}].decisionStatus"),
    )?;

    if !STATUSES.contains(&decision_status.as_str()) {
        return Err(PluginError::invalid_params(format!(
            "turns[{index}].decisionStatus must be one of {}",
            STATUSES.join(", ")
        )));
    }

    let user_answer = optional_string(obj, "userAnswer", &format!("turns[{index}].userAnswer"))?;
    if decision_status == "resolved" && user_answer.is_empty() {
        return Err(PluginError::invalid_params(format!(
            "turns[{index}].userAnswer is required for resolved turns"
        )));
    }

    let notes = optional_string(obj, "notes", &format!("turns[{index}].notes"))?;

    Ok(GrillTurn {
        question,
        recommended_answer,
        user_answer,
        decision_status,
        notes,
    })
}

/// Validate that `path` is a safe relative path inside the session working directory.
pub fn validate_output_path(path: &str) -> PluginResult<()> {
    if path.is_empty() {
        return Err(PluginError::invalid_params("path must not be empty"));
    }
    if path.contains('\0') {
        return Err(PluginError::invalid_params("path must not contain NUL"));
    }
    let bytes = path.as_bytes();
    let has_drive_prefix = bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'/' || bytes[2] == b'\\');
    if path.starts_with('/') || path.starts_with('\\') || has_drive_prefix {
        return Err(PluginError::invalid_params(
            "path must be relative to the session working directory",
        ));
    }

    let normalized = path.replace('\\', "/");
    for part in normalized.split('/') {
        if part == ".." {
            return Err(PluginError::invalid_params("path must not contain '..'"));
        }
    }
    Ok(())
}

/// Render the `/grill-me` chat interview prompt injected into the session.
pub fn interview_prompt(plan: &str, needs_plan: bool) -> String {
    let mut lines = vec![
        "You are running /grill-me, a chat-driven design interview.",
        "",
        "Plan:",
        plan,
        "",
        "Protocol:",
        "- Investigate codebase-answerable facts before asking. Do not ask the user to repeat facts the code establishes.",
        "- Ask exactly one question at a time in normal chat. Never use a form, dialog, or UI request.",
        "- After each user answer, call grill_record_turns with the explicit answer. Use resolved only when the user actually answered; otherwise use open or needs-codebase-check.",
        "- Do not invent answers and do not record the same answer twice.",
        "- Evaluate conflicts and remaining ambiguity before asking the next question.",
        "- When the interview is complete, or the user asks to stop, call grill_save_results with summary, agreedDecisions, openRisks, and nextDecisionNeeded.",
        "- Tell the user where the result was saved.",
    ];
    if needs_plan {
        lines.push("");
        lines.push(
            "No plan was supplied. Your first question must ask for a concrete plan; record the answer as the first turn with question \"What is the plan?\".",
        );
    }
    lines.join("\n")
}

fn render_markdown(
    state: &SessionState,
    options: &serde_json::Map<String, Value>,
) -> PluginResult<String> {
    let summary = optional_string(options, "summary", "summary")?;
    let agreed_decisions = optional_string_list(options, "agreedDecisions", "agreedDecisions")?;
    let open_risks = optional_string_list(options, "openRisks", "openRisks")?;
    let next_decision_needed =
        optional_string(options, "nextDecisionNeeded", "nextDecisionNeeded")?;

    let mut lines: Vec<String> = Vec::new();
    lines.push("# Grill Me Results".to_owned());
    lines.push(String::new());
    lines.push("## Plan".to_owned());
    lines.push(String::new());
    lines.push(if state.plan.is_empty() {
        "_(none recorded)_".to_owned()
    } else {
        state.plan.clone()
    });
    lines.push(String::new());

    if !summary.is_empty() {
        lines.push("## Shared Understanding".to_owned());
        lines.push(String::new());
        lines.push(summary);
        lines.push(String::new());
    }

    lines.push("## Questions and Answers".to_owned());
    lines.push(String::new());
    if state.turns.is_empty() {
        lines.push("_(No turns recorded.)_".to_owned());
        lines.push(String::new());
    } else {
        for (index, turn) in state.turns.iter().enumerate() {
            lines.push(format!("### {}. {}", index + 1, turn.question));
            lines.push(String::new());
            lines.push(format!(
                "**Recommended answer:** {}",
                if turn.recommended_answer.is_empty() {
                    "_(none)_"
                } else {
                    &turn.recommended_answer
                }
            ));
            lines.push(String::new());
            lines.push(format!(
                "**User answer:** {}",
                if turn.user_answer.is_empty() {
                    "_(not recorded)_"
                } else {
                    &turn.user_answer
                }
            ));
            lines.push(String::new());
            lines.push(format!("**Status:** {}", turn.decision_status));
            lines.push(String::new());
            if !turn.notes.is_empty() {
                lines.push(format!("**Notes:** {}", turn.notes));
                lines.push(String::new());
            }
        }
    }

    if !agreed_decisions.is_empty() {
        lines.push("## Agreed Decisions".to_owned());
        lines.push(String::new());
        for decision in agreed_decisions {
            lines.push(format!("- {decision}"));
        }
        lines.push(String::new());
    }

    if !open_risks.is_empty() {
        lines.push("## Open Risks".to_owned());
        lines.push(String::new());
        for risk in open_risks {
            lines.push(format!("- {risk}"));
        }
        lines.push(String::new());
    }

    if !next_decision_needed.is_empty() {
        lines.push("## Next Decision Needed".to_owned());
        lines.push(String::new());
        lines.push(next_decision_needed);
        lines.push(String::new());
    }

    Ok(lines.join("\n"))
}

fn unwrap_written_path(raw: String) -> String {
    if raw.trim_start().starts_with('{')
        && let Ok(parsed) = serde_json::from_str::<Value>(&raw)
        && let Some(path) = parsed.get("path").and_then(Value::as_str)
    {
        return path.to_owned();
    }
    raw
}

impl Plugin for GrillMePlugin {
    type Config = EmptyConfig;

    fn register(&self, reg: &mut Registrar, _config: &Self::Config) -> PluginResult<()> {
        reg.on(HookEvent::SessionStart)
            .on(HookEvent::SessionShutdown)
            .command(CommandSpec {
                name: "grill-me".to_owned(),
                description: "Start a chat-driven design interview.".to_owned(),
                argument_hint: Some("[plan or goal]".to_owned()),
            })
            .tool(ToolSpec {
                name: "grill_record_turns".to_owned(),
                label: Some("Grill Record Turns".to_owned()),
                description:
                    "Record one or more /grill-me questions and explicit user answers for the current session."
                        .to_owned(),
                execution_mode: ExecutionMode::Sequential,
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "turns": {
                            "type": "array",
                            "minItems": 1,
                            "maxItems": MAX_TURNS,
                            "items": {
                                "type": "object",
                                "properties": {
                                    "question": { "type": "string" },
                                    "recommendedAnswer": { "type": "string" },
                                    "userAnswer": { "type": "string" },
                                    "decisionStatus": {
                                        "type": "string",
                                        "enum": STATUSES,
                                    },
                                    "notes": { "type": "string" }
                                },
                                "required": ["question", "recommendedAnswer", "decisionStatus"],
                                "additionalProperties": false
                            }
                        }
                    },
                    "required": ["turns"],
                    "additionalProperties": false
                }),
            })
            .tool(ToolSpec {
                name: "grill_save_results".to_owned(),
                label: Some("Grill Save Results".to_owned()),
                description:
                    "Save the current /grill-me interview as Markdown inside the session working directory."
                        .to_owned(),
                execution_mode: ExecutionMode::Sequential,
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "summary": { "type": "string" },
                        "agreedDecisions": { "type": "array", "items": { "type": "string" } },
                        "openRisks": { "type": "array", "items": { "type": "string" } },
                        "nextDecisionNeeded": { "type": "string" }
                    },
                    "additionalProperties": false
                }),
            });
        Ok(())
    }

    fn shutdown(&self) {
        self.lock_sessions().clear();
    }

    fn execute_command(
        &self,
        name: &str,
        args: &str,
        ctx: &SessionCtx,
    ) -> PluginResult<CommandOutput> {
        if name != "grill-me" {
            return Err(PluginError::unsupported(format!("unknown command: {name}")));
        }
        let trimmed = args.trim();
        let needs_plan = trimmed.is_empty();
        let stored_plan = if needs_plan {
            "(no plan supplied)".to_owned()
        } else {
            trimmed.to_owned()
        };

        {
            let mut sessions = self.lock_sessions();
            let state = sessions.entry(ctx.session_id.clone()).or_default();
            state.plan = stored_plan.clone();
            state.turns.clear();
        }

        host::info(format!("grill-me started for session {}", ctx.session_id));
        Ok(CommandOutput::prompt(interview_prompt(
            &stored_plan,
            needs_plan,
        )))
    }

    fn execute_tool(&self, name: &str, input: Value, ctx: &SessionCtx) -> PluginResult<ToolOutput> {
        match name {
            "grill_record_turns" => {
                let Some(turns) = input.get("turns").and_then(Value::as_array) else {
                    return Err(PluginError::invalid_params("turns must be an array"));
                };
                if turns.is_empty() || turns.len() > MAX_TURNS {
                    return Err(PluginError::invalid_params(format!(
                        "turns must contain 1-{MAX_TURNS} entries"
                    )));
                }

                // Validate every turn up front so any invalid entry rejects the entire batch.
                let normalized: Vec<GrillTurn> = turns
                    .iter()
                    .enumerate()
                    .map(|(index, item)| validate_turn(item, index))
                    .collect::<PluginResult<Vec<_>>>()?;

                let recorded = normalized.len();
                let total = {
                    let mut sessions = self.lock_sessions();
                    let state = sessions.entry(ctx.session_id.clone()).or_default();
                    state.turns.extend(normalized);
                    state.turns.len()
                };

                host::info(format!(
                    "grill-me recorded {recorded} turn(s) for {}",
                    ctx.session_id
                ));
                Ok(ToolOutput::text(format!(
                    "Recorded {recorded} turn(s); {total} total for this session."
                ))
                .with_details(json!({
                    "sessionId": ctx.session_id,
                    "recorded": recorded,
                    "total": total,
                })))
            }
            "grill_save_results" => {
                let empty_map = serde_json::Map::new();
                let options = input.as_object().unwrap_or(&empty_map);
                let requested_path = match options.get("path") {
                    Some(Value::String(raw)) if !raw.trim().is_empty() => raw.trim().to_owned(),
                    None | Some(Value::Null) => DEFAULT_OUTPUT.to_owned(),
                    Some(Value::String(_)) => DEFAULT_OUTPUT.to_owned(),
                    Some(_) => {
                        return Err(PluginError::invalid_params("path must be a string"));
                    }
                };
                validate_output_path(&requested_path)?;

                let state_snapshot = {
                    let mut sessions = self.lock_sessions();
                    sessions.entry(ctx.session_id.clone()).or_default().clone()
                };
                let markdown = render_markdown(&state_snapshot, options)?;
                let written =
                    unwrap_written_path(host::fs::write(&requested_path, markdown.as_bytes())?);
                host::info(format!("grill-me saved {written}"));

                Ok(
                    ToolOutput::text(format!("Saved grill results to {written}")).with_details(
                        json!({
                            "path": written,
                            "turns": state_snapshot.turns.len(),
                        }),
                    ),
                )
            }
            _ => Err(PluginError::unsupported(format!("unknown tool: {name}"))),
        }
    }

    fn on_hook(&self, event: HookEvent, _payload: Value, ctx: &SessionCtx) -> PluginResult<Value> {
        match event {
            HookEvent::SessionStart => {
                self.lock_sessions()
                    .entry(ctx.session_id.clone())
                    .or_default();
            }
            HookEvent::SessionShutdown => {
                self.lock_sessions().remove(&ctx.session_id);
            }
            _ => {}
        }
        Ok(json!({}))
    }
}

export_plugin!(GrillMePlugin);

#[cfg(test)]
mod tests {
    use serde_json::json;
    use vanora_plugin_sdk::{ErrorCode, HookEvent, MockHost, SessionCtx};

    use super::*;

    #[test]
    fn registers_grill_me_command_tools_and_session_hooks() {
        let runner = plugin_runner();
        let reg = runner.activate_default().expect("activate");

        assert_eq!(reg.commands.len(), 1);
        assert_eq!(reg.commands[0].name, "grill-me");
        assert_eq!(
            reg.commands[0].argument_hint.as_deref(),
            Some("[plan or goal]")
        );

        let tool_names: Vec<&str> = reg.tools.iter().map(|tool| tool.name.as_str()).collect();
        assert_eq!(tool_names, vec!["grill_record_turns", "grill_save_results"]);
        assert_eq!(
            reg.events,
            vec![HookEvent::SessionStart, HookEvent::SessionShutdown]
        );
    }

    #[test]
    fn resolved_turn_missing_user_answer_rejects_entire_batch() {
        let mock = MockHost::new();
        MockHost::scope(&mock, || {
            let runner = plugin_runner();
            runner.activate_default().unwrap();
            let ctx = SessionCtx::new("session-a", "/tmp/work");

            runner
                .execute_command("grill-me", "Design durable cache", &ctx)
                .unwrap();

            let err = runner
                .execute_tool(
                    "grill_record_turns",
                    json!({
                        "turns": [
                            {
                                "question": "Eviction policy?",
                                "recommendedAnswer": "LRU",
                                "userAnswer": "LRU",
                                "decisionStatus": "resolved"
                            },
                            {
                                "question": "Persistence format?",
                                "recommendedAnswer": "SQLite",
                                "decisionStatus": "resolved"
                            }
                        ]
                    }),
                    &ctx,
                )
                .expect_err("missing userAnswer on resolved turn must fail");
            assert_eq!(err.code, ErrorCode::InvalidParams);
            assert!(err.message.contains("turns[1].userAnswer"));

            // Ensure the first valid turn in the rejected batch was NOT recorded.
            runner
                .execute_tool("grill_save_results", json!({}), &ctx)
                .unwrap();
        });

        let saved = mock.read_written_string("GRILL-ME.md").unwrap();
        assert!(saved.contains("_(No turns recorded.)_"));
    }

    #[test]
    fn saves_complete_markdown_with_plan_qa_decisions_risks_and_next_decision() {
        let mock = MockHost::new();
        MockHost::scope(&mock, || {
            let runner = plugin_runner();
            runner.activate_default().unwrap();
            let ctx = SessionCtx::new("grill-session", "/tmp/work");

            let cmd = runner
                .execute_command("grill-me", "add offline sync", &ctx)
                .unwrap();
            assert!(
                cmd.prompt
                    .as_deref()
                    .is_some_and(|prompt| prompt.contains("add offline sync"))
            );

            let recorded = runner
                .execute_tool(
                    "grill_record_turns",
                    json!({
                        "turns": [
                            {
                                "question": "Which side wins conflicts?",
                                "recommendedAnswer": "Server",
                                "userAnswer": "Server",
                                "decisionStatus": "resolved",
                                "notes": "Deterministic LWW tie-break"
                            },
                            {
                                "question": "Max offline queue size?",
                                "recommendedAnswer": "1000 ops",
                                "decisionStatus": "open"
                            }
                        ]
                    }),
                    &ctx,
                )
                .unwrap();
            assert!(!recorded.is_error);
            assert_eq!(recorded.details.unwrap()["total"], 2);

            let saved = runner
                .execute_tool(
                    "grill_save_results",
                    json!({
                        "summary": "Server authority with bounded offline replay.",
                        "agreedDecisions": ["Server wins", "Idempotent mutation IDs"],
                        "openRisks": ["Conflict UI"],
                        "nextDecisionNeeded": "Retry limit"
                    }),
                    &ctx,
                )
                .unwrap();
            assert!(!saved.is_error);
        });

        let content = mock
            .read_written_string("GRILL-ME.md")
            .expect("GRILL-ME.md written");
        assert!(content.contains("# Grill Me Results"));
        assert!(content.contains("## Plan\n\nadd offline sync"));
        assert!(content.contains("## Shared Understanding\n\nServer authority"));
        assert!(content.contains("### 1. Which side wins conflicts?"));
        assert!(content.contains("**Notes:** Deterministic LWW tie-break"));
        assert!(content.contains("### 2. Max offline queue size?"));
        assert!(content.contains("**User answer:** _(not recorded)_"));
        assert!(content.contains("## Agreed Decisions\n\n- Server wins"));
        assert!(content.contains("## Open Risks\n\n- Conflict UI"));
        assert!(content.contains("## Next Decision Needed\n\nRetry limit"));
    }

    #[test]
    fn rejects_parent_traversal_and_absolute_output_paths() {
        let mock = MockHost::new();
        MockHost::scope(&mock, || {
            let runner = plugin_runner();
            runner.activate_default().unwrap();
            let ctx = SessionCtx::new("session-sec", "/tmp/work");

            for bad_path in [
                "../escape.md",
                "nested/../../escape.md",
                "/etc/passwd",
                "C:\\out.md",
            ] {
                let err = runner
                    .execute_tool("grill_save_results", json!({ "path": bad_path }), &ctx)
                    .expect_err("bad path must be rejected");
                assert_eq!(err.code, ErrorCode::InvalidParams);
            }
        });
        assert!(mock.written_files().is_empty());
    }

    #[test]
    fn isolates_parallel_sessions_and_cleans_up_on_session_shutdown() {
        let mock = MockHost::new();
        MockHost::scope(&mock, || {
            let runner = plugin_runner();
            runner.activate_default().unwrap();
            let ctx_a = SessionCtx::new("session-alpha", "/tmp/work");
            let ctx_b = SessionCtx::new("session-beta", "/tmp/work");

            runner
                .on_hook_event(HookEvent::SessionStart, json!({}), &ctx_a)
                .unwrap();
            runner
                .on_hook_event(HookEvent::SessionStart, json!({}), &ctx_b)
                .unwrap();

            runner
                .execute_command("grill-me", "Plan Alpha", &ctx_a)
                .unwrap();
            runner
                .execute_command("grill-me", "Plan Beta", &ctx_b)
                .unwrap();

            runner
                .execute_tool(
                    "grill_record_turns",
                    json!({
                        "turns": [{
                            "question": "Alpha question?",
                            "recommendedAnswer": "A1",
                            "userAnswer": "A1",
                            "decisionStatus": "resolved"
                        }]
                    }),
                    &ctx_a,
                )
                .unwrap();

            runner
                .execute_tool(
                    "grill_record_turns",
                    json!({
                        "turns": [{
                            "question": "Beta question?",
                            "recommendedAnswer": "B1",
                            "decisionStatus": "needs-codebase-check"
                        }]
                    }),
                    &ctx_b,
                )
                .unwrap();

            runner
                .execute_tool("grill_save_results", json!({ "path": "alpha.md" }), &ctx_a)
                .unwrap();
            runner
                .execute_tool("grill_save_results", json!({ "path": "beta.md" }), &ctx_b)
                .unwrap();

            runner
                .on_hook_event(HookEvent::SessionShutdown, json!({}), &ctx_a)
                .unwrap();
            runner
                .execute_tool(
                    "grill_save_results",
                    json!({ "path": "alpha-after-shutdown.md" }),
                    &ctx_a,
                )
                .unwrap();
        });

        let alpha = mock.read_written_string("alpha.md").unwrap();
        let beta = mock.read_written_string("beta.md").unwrap();
        let alpha_reset = mock.read_written_string("alpha-after-shutdown.md").unwrap();

        assert!(alpha.contains("Plan Alpha"));
        assert!(alpha.contains("Alpha question?"));
        assert!(!alpha.contains("Beta question?"));

        assert!(beta.contains("Plan Beta"));
        assert!(beta.contains("Beta question?"));
        assert!(!beta.contains("Alpha question?"));

        assert!(alpha_reset.contains("_(none recorded)_"));
        assert!(alpha_reset.contains("_(No turns recorded.)_"));
    }
}
