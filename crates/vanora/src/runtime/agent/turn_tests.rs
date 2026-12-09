//! Turn accounting and persistence tests.

use super::*;

#[test]
fn in_flight_goal_usage_excludes_pauses_and_replacements() {
    use serde_json::json;

    let mut goal = GoalState::default();
    goal.execute(&json!({"action":"set", "title":"Original work"}))
        .unwrap();
    let start = Instant::now();
    let mut clock = GoalWorkClock::new(goal.active().map(|goal| goal.id), start);
    clock.account(&mut goal, start + Duration::from_secs(2), 0);
    goal.pause().unwrap();
    clock.account(&mut goal, start + Duration::from_secs(7), 0);
    goal.resume().unwrap();
    clock.account(&mut goal, start + Duration::from_secs(8), 12);
    assert_eq!(goal.active().unwrap().time_used_seconds, 3);
    assert_eq!(goal.active().unwrap().tokens_used, 12);

    goal.clear().unwrap();
    goal.execute(&json!({"action":"set", "title":"Replacement"}))
        .unwrap();
    clock.account(&mut goal, start + Duration::from_secs(9), 20);
    assert_eq!(goal.active().unwrap().time_used_seconds, 0);
    assert_eq!(goal.active().unwrap().tokens_used, 0);
}

#[test]
fn failed_assistant_persistence_does_not_enter_the_active_context() {
    let mut messages = vec![Message::User("Earlier prompt".to_owned())];
    let mut persist = |_: &Message| -> Result<()> { anyhow::bail!("session store unavailable") };
    let assistant = Message::Assistant {
        text: "Streamed response".to_owned(),
        tool_calls: Vec::new(),
        usage: None,
        stop_reason: Some("stop".to_owned()),
        response_id: None,
        replay: None,
    };

    let result = append_message(&mut messages, assistant, &mut persist);

    assert!(result.is_err());
    assert_eq!(messages.len(), 1);
    assert!(matches!(&messages[0], Message::User(text) if text == "Earlier prompt"));
}

#[test]
fn tool_call_requests_subagent_fork_matches_agent_and_legacy_subagent_names() {
    for name in ["agent", "subagent"] {
        assert!(tool_call_requests_subagent_fork(&ToolCall {
            id: "call-1".to_owned(),
            name: name.to_owned(),
            input: serde_json::json!({ "prompt": "inspect", "context": "fork" }),
            arguments_error: None,
        }));
        assert!(tool_call_requests_subagent_fork(&ToolCall {
            id: "call-2".to_owned(),
            name: name.to_owned(),
            input: serde_json::json!({
                "tasks": [{ "prompt": "inspect", "context": "fork" }]
            }),
            arguments_error: None,
        }));
        assert!(tool_call_requests_subagent_fork(&ToolCall {
            id: "call-3".to_owned(),
            name: name.to_owned(),
            input: serde_json::json!({
                "chain": [{ "prompt": "inspect", "context": "fork" }]
            }),
            arguments_error: None,
        }));
        assert!(!tool_call_requests_subagent_fork(&ToolCall {
            id: "call-4".to_owned(),
            name: name.to_owned(),
            input: serde_json::json!({ "prompt": "inspect", "context": "fresh" }),
            arguments_error: None,
        }));
    }
    assert!(!tool_call_requests_subagent_fork(&ToolCall {
        id: "call-5".to_owned(),
        name: "read".to_owned(),
        input: serde_json::json!({ "context": "fork" }),
        arguments_error: None,
    }));
}
