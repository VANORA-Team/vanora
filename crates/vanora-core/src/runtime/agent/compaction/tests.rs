use super::*;
use crate::runtime::model::{
    PiAssistantMessage, PiStopReason, PiThinkingContent, PiUsage, ToolCall,
};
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
        // A fork can include the partial reply without its separate context edit.
        assistant_response("Superseded draft", "steered", None),
        local_checkpoint(2, None),
        Message::User("Continue".to_owned()),
    ];

    let projected = project_context_excluding(&messages, LOCAL_IDENTITY, &HashSet::from([3]));

    assert_local_projection(&projected, &[&messages[1], &messages[2], &messages[6]]);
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
    let checkpoint = ServerCompactionCheckpoint {
        preceding_assistant_blocks: None,
        preceding_timing_items: None,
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
        server_compaction_checkpoint_message(&checkpoint).unwrap(),
        Message::User("Continue".to_owned()),
    ];

    let projected = project_context_excluding(&messages, CODEX_IDENTITY, &HashSet::from([3]));

    assert_messages(
        &projected,
        &[&messages[1], &messages[2], &messages[4], &messages[5]],
    );

    // A different model can use the retained exchange without the opaque item.
    let switched = project_context_excluding(&messages, LOCAL_IDENTITY, &HashSet::from([3]));
    assert_messages(&switched, &[&messages[1], &messages[2], &messages[5]]);
}

// Replay thinking is part of the context a provider receives, so compaction
// must count it even when the legacy assistant text projection is empty.
#[test]
fn replay_thinking_counts_toward_the_context_estimate() {
    let thinking = "Reason about the checkpoint boundary. ".repeat(20);
    let messages = [Message::Assistant {
        text: String::new(),
        tool_calls: Vec::new(),
        usage: None,
        stop_reason: Some("stop".to_owned()),
        response_id: None,
        replay: Some(Box::new(PiAssistantMessage {
            content: vec![PiAssistantContent::Thinking(PiThinkingContent {
                thinking: thinking.clone(),
                thinking_signature: None,
                redacted: None,
            })],
            api: LOCAL_IDENTITY.1.to_owned(),
            provider: LOCAL_IDENTITY.0.to_owned(),
            model: LOCAL_IDENTITY.2.to_owned(),
            response_model: None,
            response_id: None,
            provider_thinking_level: None,
            thinking_level: None,
            usage: PiUsage::default(),
            stop_reason: PiStopReason::Stop,
            error_message: None,
            diagnostics: Vec::new(),
            deferred: None,
            raw_stop_reason: None,
            end_turn: None,
            timestamp: 0,
            duration_ms: None,
            first_token_ms: None,
            writing_ms: None,
            writing_tokens: None,
            responses_timing: Vec::new(),
            reasoning_deadline_ms: None,
        })),
    }];
    let view = ContextView::new(&messages, LOCAL_IDENTITY, &HashSet::new());

    assert_eq!(
        view.estimated_tokens(&messages, &HashSet::new()),
        estimate::estimate_text_tokens(&thinking)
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
        usage: total_tokens.map(|total_tokens| crate::runtime::ProviderUsage {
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
