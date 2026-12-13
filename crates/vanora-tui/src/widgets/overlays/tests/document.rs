use super::super::document::transcript_document;
use super::fixtures::{app_with, partial_call, rows_text};
use crate::widgets::init_test_theme;

#[test]
fn a_tool_call_shows_its_card_only_once_the_model_has_written_all_of_it() {
    init_test_theme();
    let mut app = app_with(|app| {
        app.streaming_tool_calls.insert(
            0,
            partial_call("call-1", "bash", "{\"command\":\"cargo test --wor"),
        );
    });
    app.show_streaming_tool_details = false;
    let placeholder = rows_text(&transcript_document(&app, 80));
    assert_eq!(
        placeholder.len(),
        3,
        "a call still being written is one row: {placeholder:?}"
    );
    assert!(
        placeholder[0].is_empty() && placeholder[2].is_empty(),
        "{placeholder:?}"
    );
    assert!(!placeholder[1].is_empty(), "{placeholder:?}");
    assert!(
        !placeholder[1].contains("cargo test --wor"),
        "the partial arguments are not painted: {placeholder:?}"
    );

    app.show_streaming_tool_details = true;
    let expanded_placeholder = rows_text(&transcript_document(&app, 80));
    assert_eq!(
        expanded_placeholder, placeholder,
        "expanded or not, a partial call is one placeholder row"
    );
    app.show_streaming_tool_details = false;

    // The provider closes the call with its whole arguments, and the card takes the row's
    // place.
    app.handle_agent_event(vanora_core::runtime::AgentEvent::AssistantStream {
        event: vanora_core::runtime::AssistantStreamEvent::ToolCallEnd {
            content_index: 0,
            id: "call-1".to_owned(),
            name: "bash".to_owned(),
            arguments: serde_json::json!({"command": "cargo test --workspace"}),
            arguments_error: None,
        },
    });
    let collapsed = rows_text(&transcript_document(&app, 80));
    assert!(
        collapsed
            .iter()
            .any(|row| row.contains("$ cargo test --workspace")),
        "the whole call paints the bash card: {collapsed:?}"
    );
    assert_ne!(
        collapsed, placeholder,
        "the card takes the placeholder's place: {collapsed:?}"
    );

    app.show_streaming_tool_details = true;
    let expanded = rows_text(&transcript_document(&app, 80));
    assert!(
        expanded.iter().any(|row| row.contains("Tool details")),
        "the expanded card opens its details: {expanded:?}"
    );
}
