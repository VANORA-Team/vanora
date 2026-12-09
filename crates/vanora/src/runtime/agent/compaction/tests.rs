use super::*;
use crate::runtime::agent::CompactionSettings;
use crate::runtime::model::{SERVER_COMPACTION_STOP_REASON, ToolCall};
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
    let checkpoint = ServerCompactionCheckpoint {
        preceding_assistant_blocks: None,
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
    let view = ContextView::new(&messages, LOCAL_IDENTITY, &excluded);

    assert_eq!(
        view.estimated_tokens(&messages, &excluded),
        visible_usage + estimate_message_tokens(&messages[3]),
    );
}

#[test]
fn excluded_bash_message_does_not_inflate_context_estimate_or_projection() {
    let huge_bash = Message::User(format!(
        "Ran `cat big.log`\n```\n{}\n```",
        "x".repeat(200_000)
    ));
    let messages = [
        Message::User("Hello".to_owned()),
        assistant_response("Hi", "stop", Some(50)),
        huge_bash,
        Message::User("Next".to_owned()),
    ];
    let excluded = HashSet::from([2]);
    let view = ContextView::new(&messages, LOCAL_IDENTITY, &excluded);

    assert_eq!(
        view.estimated_tokens(&messages, &excluded),
        50 + estimate_message_tokens(&messages[3]),
        "excluded !! bash output must not inflate context token estimates"
    );
    let projected = view.request_messages(&messages);
    assert_messages(&projected, &[&messages[0], &messages[1], &messages[3]]);
}

#[test]
fn context_estimate_without_usage_counts_the_codex_compacted_state() {
    let checkpoint = ServerCompactionCheckpoint {
        preceding_assistant_blocks: None,
        version: 1,
        provider: CODEX_IDENTITY.0.to_owned(),
        api: CODEX_IDENTITY.1.to_owned(),
        model: CODEX_IDENTITY.2.to_owned(),
        compaction_item: json!({"type": "compaction", "encrypted_content": "opaque-fixture"}),
        retained_messages: 0,
        retained_source_start: None,
        tokens_before: 50_000,
        response_id: None,
        compacted_tokens: Some(25),
        usage: None,
    };
    let messages = [
        Message::User("Earlier conversation".to_owned()),
        server_compaction_checkpoint_message(&checkpoint).unwrap(),
        Message::User("Continue".to_owned()),
    ];
    let excluded = HashSet::new();

    let view = ContextView::new(&messages, CODEX_IDENTITY, &excluded);

    // The opaque item itself is not estimated; the server's count stands in
    // for the state it replaces.
    assert_eq!(
        view.estimated_tokens(&messages, &excluded),
        25 + estimate_message_tokens(&messages[2]),
    );
}

#[test]
fn request_context_borrows_a_contiguous_projection() {
    let messages = [
        Message::User("First".to_owned()),
        assistant_response("Reply", "stop", Some(10)),
        Message::User("Second".to_owned()),
    ];

    let view = ContextView::new(&messages, LOCAL_IDENTITY, &HashSet::new());
    let request = view.request_messages(&messages);

    assert!(matches!(request, Cow::Borrowed(_)));
    assert_messages(&request, &[&messages[0], &messages[1], &messages[2]]);
}

#[test]
fn request_context_copies_around_an_omission_or_summary() {
    let messages = [
        Message::User("First".to_owned()),
        assistant_response("Omitted reply", "error", None),
        Message::User("Second".to_owned()),
    ];
    let view = ContextView::new(&messages, LOCAL_IDENTITY, &HashSet::from([1]));
    let request = view.request_messages(&messages);
    assert!(matches!(request, Cow::Owned(_)));
    assert_messages(&request, &[&messages[0], &messages[2]]);

    let [tool_call, tool_result] = tool_exchange();
    let messages = [
        Message::User("Earlier conversation".to_owned()),
        tool_call,
        tool_result,
        local_checkpoint(2, Some(1)),
        Message::User("Continue".to_owned()),
    ];
    let view = ContextView::new(&messages, LOCAL_IDENTITY, &HashSet::new());
    let request = view.request_messages(&messages);
    assert!(matches!(request, Cow::Owned(_)));
    assert_eq!(
        serde_json::to_value(&*request).unwrap(),
        serde_json::to_value(project_context_excluding(
            &messages,
            LOCAL_IDENTITY,
            &HashSet::new()
        ))
        .unwrap(),
    );
}

#[test]
fn view_source_indices_skip_the_local_summary() {
    let [tool_call, tool_result] = tool_exchange();
    let messages = [
        Message::User("Earlier conversation".to_owned()),
        tool_call,
        tool_result,
        local_checkpoint(2, Some(1)),
        Message::User("Continue".to_owned()),
    ];

    let view = ContextView::new(&messages, LOCAL_IDENTITY, &HashSet::new());

    assert_eq!(view.len(), 4);
    assert_eq!(view.source_index(0), None);
    assert_eq!(view.source_index(1), Some(1));
    assert_eq!(view.source_index(2), Some(2));
    assert_eq!(view.source_index(3), Some(4));
    assert_eq!(view.source_index(4), None);
    let with_sources =
        project_context_with_source_indices(&messages, LOCAL_IDENTITY, &HashSet::new());
    assert_eq!(
        with_sources
            .iter()
            .map(|(_, source)| *source)
            .collect::<Vec<_>>(),
        [None, Some(1), Some(2), Some(4)],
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

#[test]
fn configured_compaction_threshold_does_not_clamp_reserve_to_half_the_window() {
    let settings = CompactionSettings {
        reserve_tokens: 16_384,
        keep_recent_tokens: 20_000,
    };
    // Pi computes `contextWindow - reserveTokens` directly. A reserve larger
    // than a small model window therefore leaves no positive headroom instead
    // of being silently reduced to half the window.
    assert_eq!(compaction_threshold(100_000, settings, None), 83_616);
    assert_eq!(compaction_threshold(1_000, settings, None), 0);
    assert_eq!(compaction_threshold(1_000, settings, Some(85)), 849);
    assert_eq!(compaction_threshold(1_001, settings, Some(85)), 850);
    assert_eq!(
        compaction_threshold(u64::MAX, settings, Some(100)),
        u64::MAX - 1
    );
}

#[test]
fn configured_keep_recent_tokens_controls_the_retained_cut() {
    let message = |text: String| Message::User(text);
    let messages = [
        message("a".repeat(400)),
        Message::Assistant {
            text: "b".repeat(400),
            tool_calls: Vec::new(),
            usage: None,
            stop_reason: Some("stop".to_owned()),
            response_id: None,
            replay: None,
        },
        message("c".repeat(400)),
    ];

    let small_tail = compaction_cut(&messages, 150, 0, false);
    let larger_tail = compaction_cut(&messages, 300, 0, false);

    assert_eq!(small_tail.first_kept, 1);
    assert_eq!(larger_tail.first_kept, 0);
}

#[test]
fn summary_transcript_truncates_long_tool_results_to_the_head() {
    let content = format!("{}TAIL", "x".repeat(2_100));
    let messages = [Message::ToolResult {
        id: CALL_ID.to_owned(),
        content,
        is_error: false,
        replay: None,
    }];

    let transcript = serialize_transcript(&messages);

    assert!(transcript.starts_with("Tool result call_read_fixture: "));
    assert!(transcript.contains(&"x".repeat(2_000)));
    assert!(transcript.contains("[... 104 more characters truncated]"));
    assert!(!transcript.contains("TAIL"));
}

#[test]
fn summary_request_options_match_pis_standalone_request_shape() {
    let main_options = crate::runtime::ProviderRequestOptions {
        max_tokens: Some(32_000),
        cache_retention: Some(crate::runtime::CacheRetention::Long),
        session_id: Some("main-session".to_owned()),
        deferred: Some(crate::runtime::DeferredOptions::Enabled(true)),
        tool_choice: Some(crate::runtime::ToolChoice::Auto),
        temperature: Some(0.7),
        ..crate::runtime::ProviderRequestOptions::default()
    };

    let summary = summary_request_options(&main_options);

    assert_eq!(summary.max_tokens, None);
    assert_eq!(
        summary.cache_retention,
        Some(crate::runtime::CacheRetention::None)
    );
    assert_eq!(summary.session_id.as_deref(), Some("main-session"));
    assert_eq!(summary.deferred, None);
    assert_eq!(summary.tool_choice, None);
    // Other request settings are inherited except the ones Pi replaces.
    assert_eq!(summary.temperature, Some(0.7));
}

#[test]
fn local_compaction_entry_round_trips_the_exact_checkpoint() {
    let entry_ids = [
        crate::runtime::EntryId::new(),
        crate::runtime::EntryId::new(),
    ];
    let message = local_checkpoint(1, Some(1));

    let data = compaction_entry_data(&message, &entry_ids).expect("compaction payload");

    assert_eq!(data["summary"], json!(SUMMARY));
    assert_eq!(data["tokensBefore"], json!(50_000));
    assert_eq!(data["firstKeptEntryId"], json!(entry_ids[1].to_string()));
    assert_eq!(data["fromHook"], json!(false));
    assert_eq!(
        data["details"]["kind"],
        json!(COMPACTION_CHECKPOINT_STOP_REASON)
    );

    let decoded = compaction_entry_message(&data).expect("decode compaction entry");
    assert_eq!(
        serde_json::to_value(decoded).unwrap(),
        serde_json::to_value(message).unwrap()
    );
}

#[test]
fn compaction_entry_omits_the_retained_id_when_the_boundary_is_unknown() {
    let entry_ids = [crate::runtime::EntryId::new()];
    let message = local_checkpoint(1, None);

    let data = compaction_entry_data(&message, &entry_ids).expect("compaction payload");

    assert!(data.get("firstKeptEntryId").is_none());
    let decoded = compaction_entry_message(&data).expect("decode compaction entry");
    assert_eq!(
        serde_json::to_value(decoded).unwrap(),
        serde_json::to_value(message).unwrap()
    );
}

#[test]
fn codex_compaction_entry_round_trips_details_usage_and_retained_boundary() {
    let entry_ids = [
        crate::runtime::EntryId::new(),
        crate::runtime::EntryId::new(),
    ];
    let checkpoint = ServerCompactionCheckpoint {
        preceding_assistant_blocks: None,
        version: 1,
        provider: CODEX_IDENTITY.0.to_owned(),
        api: CODEX_IDENTITY.1.to_owned(),
        model: CODEX_IDENTITY.2.to_owned(),
        compaction_item: json!({"type": "compaction", "encrypted_content": "opaque-fixture"}),
        retained_messages: 1,
        retained_source_start: Some(1),
        tokens_before: 50_000,
        response_id: Some("resp-codex".to_owned()),
        compacted_tokens: Some(25),
        usage: Some(crate::runtime::ProviderUsage {
            input_tokens: 100,
            output_tokens: 20,
            total_tokens: 120,
            ..Default::default()
        }),
    };
    let message = server_compaction_checkpoint_message(&checkpoint).unwrap();

    let data = compaction_entry_data(&message, &entry_ids).expect("compaction payload");

    assert_eq!(data["summary"], json!(""));
    assert_eq!(data["tokensBefore"], json!(50_000));
    assert_eq!(data["firstKeptEntryId"], json!(entry_ids[1].to_string()));
    assert_eq!(
        data["details"]["kind"],
        json!(SERVER_COMPACTION_STOP_REASON)
    );
    assert_eq!(
        data["details"]["checkpoint"]["compactionItem"]["encrypted_content"],
        json!("opaque-fixture")
    );
    assert_eq!(data["usage"]["input_tokens"], json!(100));

    let decoded = compaction_entry_message(&data).expect("decode compaction entry");
    assert_eq!(
        serde_json::to_value(decoded).unwrap(),
        serde_json::to_value(message).unwrap()
    );
}

#[test]
fn summary_request_options_generate_a_routing_id_without_a_session() {
    let main_options = crate::runtime::ProviderRequestOptions::default();

    let summary = summary_request_options(&main_options);

    let session_id = summary.session_id.expect("fresh summary routing ID");
    assert!(!session_id.is_empty());
    assert_ne!(
        summary_request_options(&main_options).session_id,
        Some(session_id)
    );
}
