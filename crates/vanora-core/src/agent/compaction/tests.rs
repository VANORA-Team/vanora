use super::*;
use crate::model::ToolCall;
use serde_json::json;

const LOCAL_IDENTITY: (&str, &str, &str) = ("openai", "openai-responses", "gpt-5.4");
const CODEX_IDENTITY: (&str, &str, &str) = ("openai-codex", "openai-codex-responses", "gpt-5.4");
const SUMMARY: &str = "Earlier context was summarized here.";
const CALL_ID: &str = "call_read_fixture";

#[test]
fn legacy_local_checkpoint_counts_visible_retained_messages() {
    let [tool_call, tool_result] = tool_exchange();
    let messages = [
        Message::User("Earlier conversation".to_owned()),
        tool_call,
        tool_result,
        assistant_response("Interrupted follow-up", "aborted", None),
        local_checkpoint(2, None),
        Message::User("Continue".to_owned()),
    ];

    let projected = project_context_excluding(&messages, LOCAL_IDENTITY, &HashSet::from([3]));

    assert_local_projection(&projected, &[&messages[1], &messages[2], &messages[5]]);
}

#[test]
fn anchored_local_checkpoint_keeps_its_boundary_after_an_omission() {
    let [tool_call, tool_result] = tool_exchange();
    let messages = [
        Message::User("Earlier conversation".to_owned()),
        tool_call,
        tool_result,
        assistant_response("Initially visible follow-up", "stop", None),
        local_checkpoint(3, Some(1)),
        Message::User("Continue".to_owned()),
    ];

    let projected = project_context_excluding(&messages, LOCAL_IDENTITY, &HashSet::new());
    assert_local_projection(
        &projected,
        &[&messages[1], &messages[2], &messages[3], &messages[5]],
    );

    let projected = project_context_excluding(&messages, LOCAL_IDENTITY, &HashSet::from([3]));
    assert_local_projection(&projected, &[&messages[1], &messages[2], &messages[5]]);
}

#[test]
fn codex_checkpoint_keeps_its_opaque_item_and_visible_tool_exchange() {
    let [tool_call, tool_result] = tool_exchange();
    let checkpoint = CodexServerCompactionCheckpoint {
        version: 1,
        provider: CODEX_IDENTITY.0.to_owned(),
        api: CODEX_IDENTITY.1.to_owned(),
        model: CODEX_IDENTITY.2.to_owned(),
        compaction_item: json!({"type": "compaction", "encrypted_content": "opaque-fixture"}),
        retained_messages: 2,
        retained_source_start: Some(1),
        tokens_before: 50_000,
        response_id: None,
        compacted_tokens: None,
        usage: None,
    };
    let messages = [
        Message::User("Earlier conversation".to_owned()),
        tool_call,
        tool_result,
        assistant_response("Interrupted follow-up", "aborted", None),
        codex_server_compaction_checkpoint_message(&checkpoint).unwrap(),
        Message::User("Continue".to_owned()),
    ];

    let projected = project_context_excluding(&messages, CODEX_IDENTITY, &HashSet::from([3]));

    assert_messages(
        &projected,
        &[&messages[1], &messages[2], &messages[4], &messages[5]],
    );
}

#[test]
fn context_estimate_uses_usage_from_the_latest_visible_attempt() {
    let visible_usage = 42;
    let messages = [
        Message::User("Earlier conversation".to_owned()),
        assistant_response("Complete response", "stop", Some(visible_usage)),
        assistant_response("Omitted response", "length", Some(100_000)),
        Message::User("Continue".to_owned()),
    ];
    let excluded = HashSet::from([2]);
    let projected = project_context_excluding(&messages, LOCAL_IDENTITY, &excluded);

    assert_eq!(
        estimate_context_tokens(&messages, &projected, LOCAL_IDENTITY, &excluded),
        visible_usage + estimate_message_tokens(&messages[3]),
    );
}

fn tool_exchange() -> [Message; 2] {
    [
        Message::Assistant {
            text: String::new(),
            tool_calls: vec![ToolCall {
                id: CALL_ID.to_owned(),
                name: "read".to_owned(),
                input: json!({"path": "fixture.txt"}),
                arguments_error: None,
            }],
            usage: None,
            stop_reason: Some("toolUse".to_owned()),
            response_id: None,
            replay: None,
        },
        Message::ToolResult {
            id: CALL_ID.to_owned(),
            content: "Fixture contents".to_owned(),
            is_error: false,
            replay: None,
        },
    ]
}

fn assistant_response(text: &str, stop_reason: &str, total_tokens: Option<u64>) -> Message {
    Message::Assistant {
        text: text.to_owned(),
        tool_calls: Vec::new(),
        usage: total_tokens.map(|total_tokens| crate::ProviderUsage {
            total_tokens,
            ..Default::default()
        }),
        stop_reason: Some(stop_reason.to_owned()),
        response_id: None,
        replay: None,
    }
}

fn local_checkpoint(retained_messages: usize, retained_source_start: Option<usize>) -> Message {
    let mut checkpoint = json!({
        "version": 1,
        "summary": SUMMARY,
        "tokensBefore": 50_000,
        "retainedMessages": retained_messages
    });
    if let Some(source_start) = retained_source_start {
        checkpoint["retainedSourceStart"] = json!(source_start);
    }
    Message::Assistant {
        text: String::new(),
        tool_calls: Vec::new(),
        usage: None,
        stop_reason: Some(COMPACTION_CHECKPOINT_STOP_REASON.to_owned()),
        response_id: Some(checkpoint.to_string()),
        replay: None,
    }
}

fn assert_local_projection(projected: &[Message], expected_tail: &[&Message]) {
    let Some((Message::User(summary), tail)) = projected.split_first() else {
        panic!("expected local compaction summary at start of projected context");
    };
    assert!(summary.starts_with(COMPACTION_SUMMARY_PREFIX));
    assert!(summary.ends_with(&format!("{SUMMARY}{COMPACTION_SUMMARY_SUFFIX}")));
    assert_messages(tail, expected_tail);
}

fn assert_messages(actual: &[Message], expected: &[&Message]) {
    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(expected).unwrap(),
    );
}
