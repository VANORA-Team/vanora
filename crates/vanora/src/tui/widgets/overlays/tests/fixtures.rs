use crate::tui::widgets::{init_test_theme, text};
use crate::tui::{
    App, BranchPicker, BranchPickerItem, BranchPickerKind, BranchPickerRow, EntryId, LineEditor,
    PromptAutocompleteItem, ScopedModel, ScopedModelsEditorItem, SessionId, SessionPicker,
    SessionPickerItem, SessionPickerMode, SessionRenameEditor, SessionTreeFilter, SessionTreeState,
    StreamingToolCall, ThinkingPicker, TreeRow, TreeTextRun, TrustPicker, display_width,
    scoped_model_key,
};
use ratatui::text::Line;
use std::{collections::HashMap, collections::HashSet, path::PathBuf};

/// The list positions every picker case covers.
pub(super) const SELECTIONS: [(&str, usize); 3] = [("first", 0), ("middle", 1), ("last", 2)];

pub(super) const WIDTHS: [usize; 3] = [40, 80, 120];

pub(super) fn frame_width(width: usize) -> u16 {
    u16::try_from(width).expect("test widths fit a frame width")
}

pub(super) fn test_app() -> App {
    init_test_theme();
    App::new("test-provider", None, "test-model", String::new(), None)
}

pub(super) fn app_with(build: impl FnOnce(&mut App)) -> App {
    let mut app = test_app();
    build(&mut app);
    app
}

pub(super) fn trust_picker_state(
    plugins: &[(&str, &str)],
    trusted: &[(&str, &str)],
) -> TrustPicker {
    let plugins = plugins
        .iter()
        .map(|(name, hash)| ((*name).to_owned(), (*hash).to_owned()))
        .collect();
    let trusted = trusted
        .iter()
        .map(|(name, hash)| ((*name).to_owned(), (*hash).to_owned()))
        .collect();
    TrustPicker::new(PathBuf::from("/work/vanora"), plugins, &trusted)
}

pub(super) fn model_item(value: &str, description: &str) -> PromptAutocompleteItem {
    PromptAutocompleteItem {
        value: value.to_owned(),
        label: value.to_owned(),
        description: description.to_owned(),
        is_directory: false,
    }
}

pub(super) fn thinking_picker_state() -> ThinkingPicker {
    ThinkingPicker {
        items: ["low", "medium", "high"]
            .into_iter()
            .map(|level| model_item(level, ""))
            .collect(),
        selected: 0,
    }
}

pub(super) fn session_items(count: usize) -> Vec<SessionPickerItem> {
    (0..count)
        .map(|index| SessionPickerItem {
            id: SessionId::new(),
            name: format!("session {index}"),
            display_name: None,
            entries: index + 3,
            cwd: None,
            last_message_at_ms: None,
            path: None,
            parent_session: None,
        })
        .collect()
}

pub(super) fn session_picker_state(
    items: Vec<SessionPickerItem>,
    selected: usize,
    rename: Option<SessionRenameEditor>,
) -> SessionPicker {
    let mut picker = SessionPicker::new(items, None, None);
    picker.selected = selected;
    if let Some(rename) = rename {
        picker.mode = SessionPickerMode::Rename(rename);
    }
    picker
}

/// One tree row for the overlay fixtures: the given indentation and the entry text painted
/// in `foreground`.
pub(super) fn tree_item(
    prefix: &str,
    text: &str,
    foreground: Option<&'static str>,
) -> BranchPickerItem {
    BranchPickerItem {
        entry_id: Some(EntryId::new()),
        row: BranchPickerRow::Tree(TreeRow {
            prefix: prefix.to_owned(),
            fold_marker: "",
            foldable: false,
            on_active_path: false,
            label: None,
            label_timestamp: None,
            content: vec![TreeTextRun {
                text: text.to_owned(),
                foreground,
            }],
        }),
    }
}

pub(super) fn tree_items(count: usize) -> Vec<BranchPickerItem> {
    (0..count)
        .map(|index| tree_item("", &format!("turn {index}"), None))
        .collect()
}

pub(super) fn fork_items(count: usize) -> Vec<BranchPickerItem> {
    (0..count)
        .map(|index| BranchPickerItem {
            entry_id: Some(EntryId::new()),
            row: BranchPickerRow::Fork(format!("turn {index}")),
        })
        .collect()
}

pub(super) fn session_tree(
    filter: SessionTreeFilter,
    search_query: &str,
    show_label_timestamps: bool,
) -> SessionTreeState {
    SessionTreeState {
        nodes: HashMap::new(),
        roots: Vec::new(),
        active_path: HashSet::new(),
        folded: HashSet::new(),
        leaf: None,
        filter,
        search_query: LineEditor::at_end(search_query),
        show_label_timestamps,
    }
}

pub(super) fn scoped_items(count: usize) -> Vec<ScopedModelsEditorItem> {
    (0..count)
        .map(|index| {
            let provider = "test-provider".to_owned();
            let model_id = format!("model-{index}");
            ScopedModelsEditorItem {
                key: scoped_model_key(&provider, &model_id),
                provider,
                model_id,
                name: format!("Model {index}"),
                current: index == 0,
            }
        })
        .collect()
}

pub(super) fn model_items(count: usize) -> Vec<PromptAutocompleteItem> {
    (0..count)
        .map(|index| {
            model_item(
                &format!("test-provider/model-{index}"),
                &format!("Model {index}"),
            )
        })
        .collect()
}

pub(super) fn scoped_models(values: &[&str]) -> Vec<ScopedModel> {
    values
        .iter()
        .map(|value| {
            let (provider, model_id) = value
                .split_once('/')
                .expect("a scoped test value has a provider and model id");
            ScopedModel {
                provider: provider.to_owned(),
                model_id: model_id.to_owned(),
                thinking_level: None,
            }
        })
        .collect()
}

/// A call the model has finished writing.
pub(super) fn streaming_call(id: &str, name: &str, arguments: &str) -> StreamingToolCall {
    StreamingToolCall {
        id: id.to_owned(),
        name: name.to_owned(),
        arguments: arguments.to_owned(),
        complete: true,
    }
}

/// A call the model is still writing.
pub(super) fn partial_call(id: &str, name: &str, arguments: &str) -> StreamingToolCall {
    StreamingToolCall {
        complete: false,
        ..streaming_call(id, name, arguments)
    }
}

pub(super) fn rows_text(rows: &[Line<'static>]) -> Vec<String> {
    rows.iter().map(row_text).collect()
}

/// A selected row's text with the `selectedBg` padding it carries out to `width` columns.
pub(super) fn selected_row_text(content: String, width: usize) -> String {
    format!(
        "{content}{}",
        " ".repeat(width.saturating_sub(display_width(&content)))
    )
}

/// The query row of a picker: the first row whose text opens with the shared `> ` prompt.
pub(super) fn query_row<'a>(rows: &'a [Line<'a>]) -> &'a Line<'a> {
    rows.iter()
        .find(|row| row_text(row).starts_with("> "))
        .expect("the picker paints a query row")
}

/// The tree's query row: pi's `  Type to search: ` prefix instead of the shared `> `.
pub(super) fn tree_query_row<'a>(rows: &'a [Line<'a>]) -> &'a Line<'a> {
    rows.iter()
        .find(|row| row_text(row).starts_with("  Type to search: "))
        .expect("the tree paints its search row")
}

/// Asserts the second-to-last row of a picker block is its footer hint and that every
/// expected key or step is on it, with the block's trailing blank row still after it.
pub(super) fn assert_panel_hint(label: &str, rows: &[Line<'_>], expected: &[&str]) {
    assert!(
        rows.len() >= 2,
        "{label}: a panel paints a footer row before its trailing blank row"
    );
    let footer = row_text(&rows[rows.len() - 2]);
    for hint in expected {
        assert!(
            footer.contains(hint),
            "{label}: the footer {footer:?} carries {hint:?}"
        );
    }
    assert_eq!(
        text::line_width(&rows[rows.len() - 1]),
        0,
        "{label}: the footer sits before the block's trailing blank row"
    );
}

pub(super) fn row_text(line: &Line<'_>) -> String {
    line.spans
        .iter()
        .map(|span| span.content.as_ref())
        .collect()
}

/// An app with the tree picker open over `items` and `tree`.
pub(super) fn tree_picker_app(
    items: Vec<BranchPickerItem>,
    selected: usize,
    tree: SessionTreeState,
) -> App {
    app_with(|app| {
        app.branch_picker = Some(BranchPicker {
            last_selected: None,
            session_id: SessionId::new(),
            kind: BranchPickerKind::Tree,
            items,
            selected,
            tree: Some(tree),
        });
    })
}

/// The index of the tree's selected row.
pub(super) fn tree_first_item_index(rows: &[Line<'_>]) -> usize {
    rows.iter()
        .position(|row| row_text(row).starts_with("› "))
        .expect("the tree paints a selected row")
}
