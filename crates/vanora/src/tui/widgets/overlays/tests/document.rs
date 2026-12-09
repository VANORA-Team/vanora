use super::super::document::transcript_document;
use super::super::transcript_dock;
use super::fixtures::{app_with, model_items, partial_call, rows_text, streaming_call};
use crate::tui::LineEditor;
use crate::tui::widgets::init_test_theme;

#[test]
fn a_tool_call_shows_its_card_only_once_the_model_has_written_all_of_it() {
    init_test_theme();
    let mut app = app_with(|app| {
        app.streaming_tool_calls.insert(
            0,
            partial_call("call-1", "bash", "{\"command\":\"cargo test --wor"),
        );
    });
    for expanded in [false, true] {
        app.show_streaming_tool_details = expanded;
        let rows = rows_text(&transcript_document(&app, 80));
        assert_eq!(
            rows,
            ["", "◌ bash · writing the call… 28B", ""],
            "a call still being written is one row, expanded or not"
        );
    }
    app.show_streaming_tool_details = false;

    // The provider closes the call with its whole arguments, and the card takes the row's
    // place.
    app.handle_agent_event(crate::runtime::AgentEvent::AssistantStream {
        event: crate::runtime::AssistantStreamEvent::ToolCallEnd {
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
    assert!(
        collapsed
            .iter()
            .all(|row| !row.contains("writing the call")),
        "{collapsed:?}"
    );
    assert!(
        collapsed
            .iter()
            .all(|row| !row.contains("[preparing tool]")),
        "no preparing placeholder remains: {collapsed:?}"
    );

    app.show_streaming_tool_details = true;
    let expanded = rows_text(&transcript_document(&app, 80));
    assert!(
        expanded.iter().any(|row| row.contains("Tool details")),
        "the expanded card opens its details: {expanded:?}"
    );
}

#[test]
fn the_document_rows_are_reused_until_their_inputs_change() {
    init_test_theme();
    let mut app = app_with(|app| {
        app.model_picker = Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
        app.show_streaming_tool_details = true;
        app.streaming_tool_calls
            .insert(0, streaming_call("call", "bash", "{}"));
    });

    let first = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
    let second = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
    assert_eq!(first, second, "the same picker state paints the same dock");
    let wider = rows_text(&transcript_dock(&app, 120, 120, usize::MAX).0);
    assert_ne!(first, wider, "a width change changes the wrapped dock rows");

    let first = rows_text(&transcript_document(&app, 80));
    let second = rows_text(&transcript_document(&app, 80));
    assert_eq!(first, second, "the same state paints the same document");

    app.streaming_tool_calls
        .get_mut(&0)
        .expect("the streamed call")
        .arguments
        .push_str("\"command\":\"make\"");
    let changed = rows_text(&transcript_document(&app, 80));
    assert_ne!(first, changed, "a tool-call delta rebuilds the document");

    let before = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
    app.model_picker.as_mut().expect("the picker").selected = 1;
    let after = rows_text(&transcript_dock(&app, 80, 80, usize::MAX).0);
    assert_ne!(before, after, "a selection change repaints the dock");
}
