use super::fixtures::app_with;
use crate::widgets::init_test_theme;
use crate::{App, conversation_request, keymap, line_text};
use serde_json::json;
use vanora_core::runtime::{AgentEvent, AssistantStreamEvent};

fn transcript_rows(app: &App, width: usize) -> Vec<String> {
    let key = app.keymap.current().display_keys(keymap::TOOLS_EXPAND);
    let request = conversation_request(app, width, &key);
    app.transcript.with_rendered(&request, |rendered| {
        (0..rendered.line_count())
            .map(|index| line_text(&rendered.line(index)))
            .collect()
    })
}

#[test]
fn a_tool_call_streams_in_place_once_the_model_has_written_all_of_it() {
    init_test_theme();
    let mut app = app_with(|_| {});
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::TextStart { content_index: 0 },
    });
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "Before the tool.\n\n".to_owned(),
    });
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ToolCallStart {
            content_index: 1,
            id: "call-1".to_owned(),
            name: "bash".to_owned(),
            arguments: String::new(),
        },
    });
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ToolCallDelta {
            content_index: 1,
            delta: "{\"command\":\"cargo test --wor".to_owned(),
        },
    });
    let placeholder = transcript_rows(&app, 80);
    assert!(
        placeholder
            .iter()
            .any(|row| row.contains("writing the call…")),
        "{placeholder:?}"
    );
    assert!(
        !placeholder
            .iter()
            .any(|row| row.contains("cargo test --wor")),
        "the partial arguments are not painted: {placeholder:?}"
    );
    let before = placeholder
        .iter()
        .position(|row| row.contains("Before the tool."))
        .expect("prose before the call");
    let writing = placeholder
        .iter()
        .position(|row| row.contains("writing the call…"))
        .expect("placeholder row");
    assert!(before < writing, "{placeholder:?}");

    app.toggle_all_tool_details();
    let expanded_placeholder = transcript_rows(&app, 80);
    assert_eq!(
        expanded_placeholder, placeholder,
        "expanded or not, a partial call is one placeholder row"
    );
    app.toggle_all_tool_details();

    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::ToolCallEnd {
            content_index: 1,
            id: "call-1".to_owned(),
            name: "bash".to_owned(),
            arguments: json!({"command": "cargo test --workspace"}),
            arguments_error: None,
        },
    });
    app.handle_agent_event(AgentEvent::AssistantStream {
        event: AssistantStreamEvent::TextStart { content_index: 2 },
    });
    app.handle_agent_event(AgentEvent::TextDelta {
        text: "After the tool.\n".to_owned(),
    });
    let collapsed = transcript_rows(&app, 80);
    let before = collapsed
        .iter()
        .position(|row| row.contains("Before the tool."))
        .expect("prose before the call");
    let card = collapsed
        .iter()
        .position(|row| row.contains("$ cargo test --workspace"))
        .expect("the whole call paints the bash card");
    let after = collapsed
        .iter()
        .position(|row| row.contains("After the tool."))
        .expect("prose after the call");
    assert!(
        before < card && card < after,
        "the card streams in place between the surrounding prose: {collapsed:?}"
    );

    app.toggle_all_tool_details();
    let expanded = transcript_rows(&app, 80);
    assert!(
        expanded.iter().any(|row| row.contains("Tool details")),
        "the expanded card opens its details: {expanded:?}"
    );

    app.toggle_all_tool_details();
    app.handle_agent_event(AgentEvent::ToolCallStart {
        id: "call-1".to_owned(),
        name: "bash".to_owned(),
        input: json!({"command": "cargo test --workspace"}),
        arguments_error: None,
    });
    app.handle_agent_event(AgentEvent::ToolCallOutput {
        id: "call-1".to_owned(),
        delta: "running\n".to_owned(),
        truncated: false,
    });
    let running = transcript_rows(&app, 80);
    assert_eq!(
        running
            .iter()
            .filter(|row| row.contains("$ cargo test --workspace"))
            .count(),
        1,
        "the runtime takes over the same card instead of adding another: {running:?}"
    );
    let before = running
        .iter()
        .position(|row| row.contains("Before the tool."))
        .expect("prose before the call");
    let card = running
        .iter()
        .position(|row| row.contains("$ cargo test --workspace"))
        .expect("running bash card");
    let after = running
        .iter()
        .position(|row| row.contains("After the tool."))
        .expect("prose after the call");
    assert!(before < card && card < after, "{running:?}");
    assert!(
        running.iter().any(|row| row.contains("running")),
        "the streamed output paints in the same card: {running:?}"
    );
}
