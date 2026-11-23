//! The composer rows: the editor borders, the input rows, the per-state hint and
//! the autocomplete menu.
//!
//! These rows were ANSI strings painted straight into cells; they build spans here
//! instead, so the styling travels as data. The `legacy_*` builders in the tests are
//! frozen copies of the strings they replaced.

use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    AccessPanel, App, InteractionKind, PromptLayout, PromptSelection, RemoteAccess,
    RemoteGrantPermission, RunState, display_width, highlight_selection_columns, keymap,
    prompt_selection_columns, sanitize_single_line, theme, thinking_theme_token, widgets::text,
};

/// The spinner glyphs the working-status border cycles through.
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];

/// The editor's horizontal inset and wrap width. Without an inset, Pi leaves the last column
/// available to its cursor at the end of a full line.
pub(crate) fn editor_columns(width: usize, padding: usize) -> (usize, usize) {
    let padding = padding.min(width.saturating_sub(1) / 2);
    let reserved = usize::from(padding == 0);
    let layout_width = width.saturating_sub(padding * 2 + reserved).max(1);
    (padding, layout_width)
}

/// The editor's top border: the working-status spinner, else the hidden-lines-above marker.
pub(crate) fn editor_top_border(app: &App, width: usize, hidden_above: usize) -> Line<'static> {
    let border = border_style(app);
    let working_status = match app.state {
        RunState::Running if app.manual_compaction_pending => Some("Compacting context…"),
        RunState::Running => Some("Working…"),
        RunState::Cancelling => Some("Cancelling…"),
        RunState::AwaitingInteraction => Some("Waiting for your reply…"),
        RunState::Connecting => Some("Connecting…"),
        RunState::Uncertain => Some("Turn state uncertain…"),
        _ => None,
    };
    let spans = if let Some(working_status) = working_status {
        let frame = app.spinner_frame % SPINNER.len();
        let spinner = SPINNER[frame];
        let fill = width.saturating_sub(6 + display_width(working_status));
        vec![
            text::span(border, "── "),
            text::span(border, spinner),
            text::span(theme::fg("muted"), format!(" {working_status} ")),
            text::span(border, "─".repeat(fill)),
        ]
    } else if hidden_above > 0 {
        vec![text::span(border, scroll_border('↑', hidden_above, width))]
    } else {
        vec![text::span(border, "─".repeat(width))]
    };
    text::line(spans)
}

/// The editor's bottom border, carrying the hidden-lines-below marker when rows are scrolled off.
pub(crate) fn editor_bottom_border(app: &App, width: usize, hidden_below: usize) -> Line<'static> {
    let content = if hidden_below > 0 {
        scroll_border('↓', hidden_below, width)
    } else {
        "─".repeat(width)
    };
    text::line(vec![text::span(border_style(app), content)])
}

/// The prompt input rows visible for `layout`, scrolled to the cursor row and padded to `width`.
///
/// `selection` paints the prompt's screen selection with the `selectedBg` token; it never changes
/// the text or the layout.
pub(crate) fn prompt_rows(
    layout: &PromptLayout,
    rows: usize,
    width: usize,
    selection: Option<(&str, &PromptSelection)>,
) -> Vec<Line<'static>> {
    input_rows(
        layout,
        rows,
        width,
        theme::fg("text"),
        |_, _, _| "",
        selection,
    )
}

/// Add `padding` blank columns to the left of each row.
pub(crate) fn pad_rows_left(mut rows: Vec<Line<'static>>, padding: usize) -> Vec<Line<'static>> {
    if padding == 0 {
        return rows;
    }
    for row in &mut rows {
        row.spans
            .insert(0, text::span(Style::default(), " ".repeat(padding)));
    }
    rows
}

/// The interaction-question input rows: the `? ` label, the scroll marker and the same cursor.
pub(crate) fn interaction_rows(
    layout: &PromptLayout,
    rows: usize,
    width: usize,
) -> Vec<Line<'static>> {
    input_rows(
        layout,
        rows,
        width,
        theme::style(None, None),
        |line_index, visible_row, scroll| {
            if line_index == 0 {
                "? "
            } else if visible_row == 0 && scroll > 0 {
                "↑ "
            } else {
                "  "
            }
        },
        None,
    )
}

/// The row under the editor content for every state that shows a hint instead of the prompt.
///
/// An interaction never lands here: its keys belong to a hint row of their own, above the
/// editor, so the editor keeps its input rows for the answer the reader is typing.
pub(crate) fn hint_row(app: &App) -> Option<Line<'static>> {
    if let Some(panel) = &app.access_panel {
        return Some(text::line(vec![text::plain(access_panel_controls(panel))]));
    }
    match app.state {
        RunState::Editing | RunState::Running | RunState::AwaitingInteraction => None,
        _ => {
            let keys = app.keymap.current();
            Some(text::line(vec![text::plain(format!(
                " {} new · {} switch · {} close · Ctrl+W delete word · Esc/q close ",
                keys.display_keys(keymap::TAB_NEW),
                keys.display_keys(keymap::TAB_NEXT),
                keys.display_keys(keymap::TAB_CLOSE),
            ))]))
        }
    }
}

/// The interaction banner: the question the agent asked, followed by the keys that answer it.
///
/// It is painted above the editor box, never inside it, so asking a question or a permission
/// never takes the row the reader types the answer on. Both rows are folded onto one line each.
pub(crate) fn interaction_banner(app: &App) -> Vec<Line<'static>> {
    let Some(request) = app.current_interaction() else {
        return Vec::new();
    };
    let (prompt, hint) = match request.kind() {
        InteractionKind::Question { question, choices } => {
            let hint = if choices.is_empty() {
                " Enter answer · Esc cancel ".to_owned()
            } else {
                " 1-9 choose · ↑/↓ pick · Enter answer · Esc cancel ".to_owned()
            };
            (sanitize_single_line(question), hint)
        }
        InteractionKind::Permission { tool_name, .. } => (
            format!("Allow tool {}?", sanitize_single_line(tool_name)),
            " a Allow once · s Allow session · d Deny · Esc cancel ".to_owned(),
        ),
        InteractionKind::PlanApproval { .. } => (
            "Approve the proposed plan?".to_owned(),
            " 1 Execute · 2 Accept edits · 3 Keep planning · 4 Deny · Esc cancel ".to_owned(),
        ),
    };
    vec![
        text::line(vec![text::plain(format!(" {prompt}"))]),
        text::line(vec![text::plain(hint)]),
    ]
}

/// The autocomplete menu rows: up to five candidates and the `(i/n)` indicator below them.
pub(crate) fn autocomplete_rows(app: &App, rows: usize, width: usize) -> Vec<Line<'static>> {
    let Some(menu) = &app.prompt_autocomplete_menu else {
        return Vec::new();
    };
    let visible_items = rows
        .min(menu.items.len())
        .min(app.autocomplete_max_visible.max(1));
    let visible_start = menu
        .selected
        .saturating_sub(visible_items / 2)
        .min(menu.items.len().saturating_sub(visible_items));
    let mut lines = Vec::new();
    for index in (visible_start..menu.items.len()).take(visible_items) {
        let item = &menu.items[index];
        let marker = if index == menu.selected { "›" } else { " " };
        let line = format!(
            " {marker} {}  {}",
            sanitize_single_line(&item.label),
            sanitize_single_line(&item.description)
        );
        let padding = width.saturating_sub(display_width(&line));
        let content = format!("{line}{}", " ".repeat(padding));
        lines.push(if index == menu.selected {
            text::line(vec![text::span(
                theme::style(Some("text"), Some("selectedBg")),
                content,
            )])
        } else {
            text::line(vec![text::span(theme::fg("muted"), content)])
        });
    }
    if rows > visible_items {
        lines.push(muted(format!(
            "  ({}/{})",
            menu.selected + 1,
            menu.items.len()
        )));
    }
    lines
}

/// The queued-message area above the editor: a blank separator, one dim row per queued steering
/// message then per queued follow-up message, and the dim dequeue hint.
///
/// Every entry collapses to one visual row, so the area keeps the queue visible without
/// reflowing the editor. An empty queue yields no rows, leaving the layout unchanged.
/// The message rows the queued block always reserves while the queue is non-empty, so the editor,
/// the status row and the transcript do not move when the second or third message arrives. The
/// block never grows past that height either: a longer queue shows its head and folds the rest
/// into one summary row, so it cannot push the transcript off the dock.
const PENDING_MESSAGE_ROWS: usize = 3;

pub(crate) fn pending_rows(
    app: &App,
    steering: &[String],
    follow_up: &[String],
    width: usize,
) -> Vec<Line<'static>> {
    let total = steering.len() + follow_up.len();
    if total == 0 {
        return Vec::new();
    }
    let mut rows = Vec::with_capacity(PENDING_MESSAGE_ROWS + 2);
    rows.push(text::line(Vec::new()));
    // A queue longer than the block shows one entry per row for all but its last row, which
    // summarises the entries it could not show.
    let summarised = total > PENDING_MESSAGE_ROWS;
    let shown = if summarised {
        PENDING_MESSAGE_ROWS - 1
    } else {
        total
    };
    let entries = steering
        .iter()
        .map(|message| ("Steering", message))
        .chain(follow_up.iter().map(|message| ("Follow-up", message)));
    for (label, message) in entries.take(shown) {
        rows.push(dim_row(
            format!("{label}: {}", sanitize_single_line(message)),
            width,
        ));
    }
    if summarised {
        rows.push(dim_row(format!("  +{} more queued", total - shown), width));
    }
    // The block keeps the height it has for a full queue, so a docked message does not resize the
    // dock and the rows below it.
    rows.extend(
        (shown + usize::from(summarised)..PENDING_MESSAGE_ROWS).map(|_| text::line(Vec::new())),
    );
    let keys = app.keymap.current();
    rows.push(dim_row(
        format!(
            "↳ {} to edit all queued messages",
            keys.display_keys(keymap::MESSAGE_DEQUEUE)
        ),
        width,
    ));
    rows
}

/// The controls row shown while the remote access panel is open.
fn access_panel_controls(panel: &AccessPanel) -> String {
    if panel.revoke_confirmation.is_some() {
        return " y confirm revoke · n cancel · Esc close ".to_owned();
    }
    if panel.created_token.is_some() {
        return " c dismiss visible token · Esc close ".to_owned();
    }
    match &panel.identity {
        RemoteAccess::Owner => {
            " ↑/↓ select · v create view token · f create full token · d revoke · r refresh · Esc close "
                .to_owned()
        }
        RemoteAccess::Grant {
            permission: RemoteGrantPermission::View,
            ..
        } => " View-only guest · prompts and cancellation disabled · Esc close ".to_owned(),
        RemoteAccess::Grant {
            permission: RemoteGrantPermission::Full,
            ..
        } => " Full-access guest · sharing controls require the owner · Esc close ".to_owned(),
    }
}

/// A `dim` row holding `content` cut to a single visual row of `width`.
///
/// `truncate_to_width` leaves style resets inside the string it returns, which a span would paint
/// as literal text, so the row clips the plain text here and adds the ellipsis itself.
fn dim_row(content: String, width: usize) -> Line<'static> {
    if width == 0 {
        return text::line(Vec::new());
    }
    let content = if display_width(&content) <= width {
        content
    } else {
        format!("{}…", text::clip_text(&content, width - 1))
    };
    text::line(vec![text::span(theme::fg("dim"), content)])
}

/// One styled span in the muted hint style.
fn muted(hint: impl Into<std::borrow::Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("muted"), hint)])
}

/// The thinking-coloured border style of the editor box.
fn border_style(app: &App) -> Style {
    theme::fg(thinking_theme_token(app.thinking_selection))
}

/// The label a hidden-lines marker carries, centred in the border with `─` filling the rest.
fn scroll_border(direction: char, hidden: usize, width: usize) -> String {
    let label = format!(" {direction} {hidden} more ");
    let label_width = display_width(&label);
    if label_width + 2 <= width {
        let left = (width - label_width) / 2;
        format!(
            "{}{}{}",
            "─".repeat(left),
            label,
            "─".repeat(width - left - label_width)
        )
    } else {
        let label = format!("─── {direction} {hidden} more ");
        let remaining = width.saturating_sub(display_width(&label));
        format!("{label}{}", "─".repeat(remaining))
    }
}

/// The rows of `layout` from the cursor row down, each labelled, cursor-marked and padded to `width`.
fn input_rows(
    layout: &PromptLayout,
    rows: usize,
    width: usize,
    style: Style,
    label: impl Fn(usize, usize, usize) -> &'static str,
    selection: Option<(&str, &PromptSelection)>,
) -> Vec<Line<'static>> {
    let scroll = layout.cursor_row.saturating_sub(rows.saturating_sub(1));
    let mut lines = Vec::new();
    for visible_row in 0..rows {
        let line_index = scroll + visible_row;
        let Some(line) = layout.lines.get(line_index) else {
            break;
        };
        let label = label(line_index, visible_row, scroll);
        let line = sanitize_single_line(line);
        let line_width = display_width(&line);
        let (spans, cursor_width) = if line_index == layout.cursor_row {
            render_prompt_line_with_fake_cursor(&line, layout.cursor_column, style)
        } else {
            (vec![text::span(style, line)], 0)
        };
        let spans = match selection.and_then(|(prompt, selection)| {
            prompt_selection_columns(prompt, layout, selection, line_index)
        }) {
            Some((start, end)) => highlight_selection_columns(text::line(spans), start, end).spans,
            None => spans,
        };
        let padding = width.saturating_sub(display_width(label) + line_width + cursor_width);
        let mut row = Vec::with_capacity(spans.len() + 2);
        if !label.is_empty() {
            row.push(text::span(style, label));
        }
        row.extend(spans);
        row.push(text::span(style, " ".repeat(padding)));
        lines.push(text::line(row));
    }
    lines
}

/// The `line` as spans with the fake cursor block at `cursor_column`.
///
/// Pi renders a reverse-video block cursor so its position remains visible while the terminal
/// hardware cursor stays hidden for the full-screen UI. The returned width is what the cursor
/// occupies: the grapheme it covers, or one blank cell at the end of the line.
fn render_prompt_line_with_fake_cursor(
    line: &str,
    cursor_column: usize,
    style: Style,
) -> (Vec<Span<'static>>, usize) {
    let cursor_style = style.add_modifier(Modifier::REVERSED);
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut column = 0usize;
    let mut cursor_rendered = false;
    for grapheme in line.graphemes(true) {
        if cursor_rendered || column != cursor_column {
            run.push_str(grapheme);
        } else {
            push_run(&mut spans, &mut run, style);
            spans.push(text::span(cursor_style, grapheme.to_owned()));
            cursor_rendered = true;
        }
        column = column.saturating_add(grapheme.width());
    }
    push_run(&mut spans, &mut run, style);
    if cursor_rendered || column != cursor_column {
        return (spans, 0);
    }
    spans.push(text::span(cursor_style, " "));
    (spans, 1)
}

fn push_run(spans: &mut Vec<Span<'static>>, run: &mut String, style: Style) {
    if !run.is_empty() {
        spans.push(text::span(style, std::mem::take(run)));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    use crate::{
        AccessPanel, BranchPicker, BranchPickerKind, DurablePanel, DurableTaskDetail,
        InteractionKind, LineEditor, RemoteAccess, RemoteCreatedGrant, RemoteDurableTask,
        RemoteGrantPermission, RemoteSessionGrant, ScopedModelsEditor, SessionId, SessionPicker,
        SettingsPicker, ThemePicker, UiInteractionRequest,
        widgets::{
            equivalence::{assert_same_row, assert_same_rows, test_app},
            init_test_theme,
        },
    };

    #[test]
    fn prompt_rows_paint_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, prompt) in prompt_cases() {
            let cursor_end = prompt.graphemes(true).count();
            for cursor in [0, cursor_end / 2, cursor_end] {
                for width in [40usize, 80, 120] {
                    let layout = crate::layout_prompt_input(&prompt, cursor, width);
                    for rows in [1usize, 3, 8] {
                        assert_same_rows(
                            &format!("prompt {label} cursor {cursor} width {width} rows {rows}"),
                            &prompt_rows(&layout, rows, width, None),
                            &legacy_prompt_rows(&layout, rows, width),
                            width as u16,
                        );
                        cases += 1;
                    }
                }
            }
        }
        assert_eq!(cases, 8 * 3 * 3 * 3);
    }

    #[test]
    fn interaction_rows_paint_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, prompt) in prompt_cases() {
            let cursor_end = prompt.graphemes(true).count();
            for cursor in [0, cursor_end / 2, cursor_end] {
                for width in [40usize, 80, 120] {
                    let layout = crate::layout_prompt_input(&prompt, cursor, width);
                    for rows in [1usize, 3, 8] {
                        assert_same_rows(
                            &format!(
                                "interaction {label} cursor {cursor} width {width} rows {rows}"
                            ),
                            &interaction_rows(&layout, rows, width),
                            &legacy_interaction_rows(&layout, rows, width),
                            width as u16,
                        );
                        cases += 1;
                    }
                }
            }
        }
        assert_eq!(cases, 8 * 3 * 3 * 3);
    }

    #[test]
    fn editor_borders_paint_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for state in [
            RunState::Connecting,
            RunState::Editing,
            RunState::Running,
            RunState::AwaitingInteraction,
            RunState::Cancelling,
            RunState::Uncertain,
            RunState::Unavailable,
        ] {
            for compaction in [false, true] {
                for spinner in [0usize, 9] {
                    for width in [40usize, 80, 120] {
                        for hidden in [0usize, 1] {
                            let mut app = test_app();
                            app.state = state;
                            app.manual_compaction_pending = compaction;
                            app.spinner_frame = spinner;
                            app.thinking_selection =
                                crate::ThinkingSelection::Level(crate::ThinkingLevel::High);
                            assert_same_row(
                                &format!(
                                    "top border {state:?} compaction {compaction} spinner {spinner} width {width} hidden {hidden}"
                                ),
                                &editor_top_border(&app, width, hidden),
                                &legacy_editor_top_border(&app, width, hidden),
                                width as u16,
                            );
                            assert_same_row(
                                &format!(
                                    "bottom border {state:?} compaction {compaction} spinner {spinner} width {width} hidden {hidden}"
                                ),
                                &editor_bottom_border(&app, width, hidden),
                                &legacy_editor_bottom_border(&app, width, hidden),
                                width as u16,
                            );
                            cases += 2;
                        }
                    }
                }
            }
        }
        assert_eq!(cases, 7 * 2 * 2 * 3 * 2 * 2);
    }

    #[test]
    fn hidden_line_markers_paint_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let app = test_app();
        let mut cases = 0;
        for hidden in [1usize, 2, 7, 12, 99] {
            for width in [40usize, 80, 120] {
                assert_same_row(
                    &format!("hidden above {hidden} width {width}"),
                    &editor_top_border(&app, width, hidden),
                    &legacy_editor_top_border(&app, width, hidden),
                    width as u16,
                );
                assert_same_row(
                    &format!("hidden below {hidden} width {width}"),
                    &editor_bottom_border(&app, width, hidden),
                    &legacy_editor_bottom_border(&app, width, hidden),
                    width as u16,
                );
                cases += 2;
            }
        }
        assert_eq!(cases, 5 * 3 * 2);
    }

    #[test]
    fn hint_rows_paint_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for (label, app, paints_hint) in hint_fixtures() {
            let line = hint_row(&app);
            let legacy = legacy_hint_row(&app);
            assert_eq!(
                line.is_some(),
                paints_hint,
                "{label}: the composer hint row appeared or disappeared"
            );
            assert_eq!(
                legacy.is_some(),
                paints_hint,
                "{label}: the legacy hint row disagrees with the composer"
            );
            let (Some(line), Some(legacy)) = (line, legacy) else {
                continue;
            };
            for width in [40u16, 80, 120] {
                assert_same_row(
                    &format!("hint {label} width {width}"),
                    &line,
                    &legacy,
                    width,
                );
                cases += 1;
            }
        }
        // Six states still paint a hint row: the five access-panel cases and the tab hint. An
        // interaction moved its keys to the banner above the editor.
        assert_eq!(cases, 6 * 3);
    }

    #[test]
    fn a_running_editor_keeps_its_prompt_instead_of_a_hint() {
        init_test_theme();
        let mut running = test_app();
        running.state = RunState::Running;
        assert!(
            hint_row(&running).is_none(),
            "the running editor paints the prompt, not the hint row"
        );
        for state in [
            RunState::Connecting,
            RunState::Cancelling,
            RunState::Uncertain,
        ] {
            let mut app = test_app();
            app.state = state;
            assert!(
                hint_row(&app).is_some(),
                "{state:?} keeps the tab hint as its input row"
            );
        }
    }

    #[test]
    fn autocomplete_rows_paint_the_same_cells_as_the_ansi_rows() {
        init_test_theme();
        let mut cases = 0;
        for items in [0usize, 1, 5, 6] {
            for selected in selections(items) {
                for rows in [0usize, 1, 3, 5, 6] {
                    let mut app = test_app();
                    app.prompt_autocomplete_menu = Some(autocomplete_menu(items, selected));
                    for width in [40usize, 80, 120] {
                        assert_same_rows(
                            &format!(
                                "autocomplete items {items} selected {selected} rows {rows} width {width}"
                            ),
                            &autocomplete_rows(&app, rows, width),
                            &legacy_autocomplete_rows(&app, rows, width),
                            width as u16,
                        );
                        cases += 1;
                    }
                }
            }
        }
        assert_eq!(cases, (1 + 1 + 2 + 2) * 5 * 3);
    }

    #[test]
    fn pending_rows_disappear_when_the_queue_is_empty() {
        init_test_theme();
        let app = test_app();
        assert!(pending_rows(&app, &[], &[], 80).is_empty());
    }

    #[test]
    fn pending_rows_list_steering_before_follow_ups_under_a_blank_row() {
        init_test_theme();
        let app = test_app();
        let steering = vec!["check the logs".to_owned()];
        let follow_up = vec!["summarize".to_owned(), "then stop".to_owned()];
        let rows = pending_rows(&app, &steering, &follow_up, 80);
        let rendered: Vec<String> = rows.iter().map(row_text).collect();
        assert_eq!(
            rendered,
            vec![
                String::new(),
                "Steering: check the logs".to_owned(),
                "Follow-up: summarize".to_owned(),
                "Follow-up: then stop".to_owned(),
                format!(
                    "↳ {} to edit all queued messages",
                    app.keymap.current().display_keys(keymap::MESSAGE_DEQUEUE)
                ),
            ]
        );
        for row in &rows {
            for span in &row.spans {
                assert_eq!(span.style, theme::fg("dim"));
            }
        }
    }

    #[test]
    fn pending_rows_keep_every_entry_on_one_row() {
        init_test_theme();
        let app = test_app();
        let steering = vec!["a\nb\tc".to_owned(), "x".repeat(200)];
        for width in [20usize, 40, 120] {
            let rows = pending_rows(&app, &steering, &[], width);
            assert_eq!(rows.len(), PENDING_MESSAGE_ROWS + 2);
            for row in &rows {
                let rendered = row_text(row);
                assert!(
                    !rendered.contains('\n') && !rendered.contains('\t'),
                    "{rendered:?}"
                );
                assert!(display_width(&rendered) <= width, "{rendered:?}");
            }
            assert_eq!(row_text(&rows[1]), "Steering: a b c");
            assert_eq!(display_width(&row_text(&rows[2])), width);
            assert!(row_text(&rows[2]).ends_with('…'));
            for row in &rows[3..=PENDING_MESSAGE_ROWS] {
                assert_eq!(row_text(row), "", "the short queue keeps the block height");
            }
        }
    }

    #[test]
    fn pending_rows_keep_the_dock_stable_for_one_to_three_messages() {
        init_test_theme();
        let app = test_app();
        let short = ["one".to_owned()];
        let full = ["one".to_owned(), "two".to_owned(), "three".to_owned()];
        let heights = [&short[..], &full[..1], &full[..2], &full[..3]]
            .into_iter()
            .map(|messages| pending_rows(&app, messages, &[], 80).len())
            .collect::<Vec<_>>();
        assert_eq!(
            heights,
            vec![PENDING_MESSAGE_ROWS + 2; 4],
            "one to three queued messages take the same dock rows"
        );
    }

    #[test]
    fn pending_rows_fold_a_long_queue_into_the_block_height() {
        init_test_theme();
        let app = test_app();
        let long = (1..=6).map(|n| format!("message {n}")).collect::<Vec<_>>();
        for (label, steering, follow_up) in [
            ("steering only", &long[..], &[][..]),
            ("both queues", &long[..2], &long[2..]),
            ("follow-ups only", &[][..], &long[..]),
        ] {
            let rows = pending_rows(&app, steering, follow_up, 80);
            assert_eq!(
                rows.len(),
                PENDING_MESSAGE_ROWS + 2,
                "{label}: the block never grows past its height"
            );
            assert_eq!(row_text(&rows[3]), "  +4 more queued", "{label}");
        }
        let rows = pending_rows(&app, &long, &[], 80);
        assert_eq!(row_text(&rows[1]), "Steering: message 1");
        assert_eq!(row_text(&rows[2]), "Steering: message 2");
    }

    fn row_text(line: &Line<'static>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    fn prompt_cases() -> Vec<(&'static str, String)> {
        vec![
            ("one line", "hello world".to_owned()),
            (
                "three lines",
                "first line\nsecond line\nthird line".to_owned(),
            ),
            (
                "eight lines",
                (1..=8)
                    .map(|n| format!("line {n}"))
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            (
                "wrapped",
                "the quick brown fox jumps over the lazy dog and keeps running far past the edge"
                    .to_owned(),
            ),
            (
                "cjk",
                "日本語のテキストです。これは折り返す長い行です".to_owned(),
            ),
            ("long word", "x".repeat(150)),
            ("trailing newline", "first\n".to_owned()),
            ("empty", String::new()),
        ]
    }

    fn selections(items: usize) -> Vec<usize> {
        let mut selections = vec![0, items.saturating_sub(1)];
        selections.dedup();
        selections
    }

    fn autocomplete_menu(items: usize, selected: usize) -> crate::PromptAutocompleteMenu {
        crate::PromptAutocompleteMenu {
            items: (0..items)
                .map(|index| crate::PromptAutocompleteItem {
                    value: format!("value-{index}"),
                    label: format!("label-{index}"),
                    description: format!("description {index}"),
                    is_directory: index % 2 == 0,
                })
                .collect(),
            selected,
        }
    }

    /// Fixture states paired with whether the composer still paints a hint row for them.
    ///
    /// The scoped-models editor, the durable panel, the pickers and view-only mode leave their
    /// keys to the status row (`widgets::status::status_line`), so the composer paints no hint
    /// row for them; the question, waiting and editing states paint the input rows instead. An
    /// interaction keeps its keys on a banner row above the editor, so it paints no hint row
    /// either and the editor keeps the row the answer is typed on.
    fn hint_fixtures() -> Vec<(&'static str, App, bool)> {
        let access_panel = |identity: RemoteAccess,
                            created_token: Option<RemoteCreatedGrant>,
                            revoke_confirmation: Option<String>| {
            let mut app = test_app();
            app.state = RunState::Running;
            app.access_panel = Some(AccessPanel {
                identity,
                session_id: "session".to_owned(),
                grants: Vec::new(),
                selected: 0,
                created_token,
                revoke_confirmation,
                status: String::new(),
            });
            app
        };
        let created_token = RemoteCreatedGrant {
            grant: RemoteSessionGrant {
                grant_id: "grant".to_owned(),
                session_id: "session".to_owned(),
                permission: RemoteGrantPermission::View,
                created_at_ms: 0,
                revoked_at_ms: None,
                expires_at_ms: None,
            },
            bearer_token: "token".to_owned(),
        };
        let view_grant = RemoteAccess::Grant {
            grant_id: "grant".to_owned(),
            session_id: "session".to_owned(),
            permission: RemoteGrantPermission::View,
            expires_at_ms: None,
        };
        let full_grant = RemoteAccess::Grant {
            grant_id: "grant".to_owned(),
            session_id: "session".to_owned(),
            permission: RemoteGrantPermission::Full,
            expires_at_ms: None,
        };

        let mut scoped = test_app();
        scoped.scoped_models_editor = Some(ScopedModelsEditor {
            items: Vec::new(),
            selected: 0,
            enabled_ids: None,
            dirty: false,
        });

        let durable = || DurablePanel {
            tasks: Vec::new(),
            selected: 0,
            loading: false,
            detail: None,
        };
        let mut durable_list = test_app();
        durable_list.durable_panel = Some(durable());
        let mut durable_detail = test_app();
        durable_detail.durable_panel = Some(DurablePanel {
            detail: Some(DurableTaskDetail {
                task: serde_json::from_value::<RemoteDurableTask>(json!({
                    "id": 1,
                    "conversationId": 1,
                    "kind": "sync",
                    "version": 1,
                    "input": {},
                    "state": {},
                }))
                .expect("durable task"),
                entries: Vec::new(),
                next_after: None,
                loading: false,
            }),
            ..durable()
        });

        let mut model_picker = test_app();
        model_picker.model_picker =
            Some(model_picker.model_picker_with(Vec::new(), LineEditor::default(), 0));
        let mut theme_picker = test_app();
        theme_picker.theme_picker = Some(ThemePicker {
            items: Vec::new(),
            selected: 0,
        });
        let mut settings_picker = test_app();
        settings_picker.settings_picker = Some(SettingsPicker {
            items: Vec::new(),
            selected: 0,
        });
        let mut session_picker = test_app();
        session_picker.session_picker = Some(SessionPicker::new(Vec::new(), None, None));
        let branch_picker = |kind: BranchPickerKind| {
            let mut app = test_app();
            app.branch_picker = Some(BranchPicker {
                last_selected: None,
                session_id: SessionId::new(),
                kind,
                items: Vec::new(),
                selected: 0,
                tree: None,
            });
            app
        };

        let mut view_only = test_app();
        view_only.remote_access = Some(view_grant.clone());

        let mut permission = test_app();
        permission.state = RunState::AwaitingInteraction;
        permission
            .pending_interactions
            .push_back(UiInteractionRequest::Remote {
                id: 1,
                kind: InteractionKind::Permission {
                    tool_name: "bash".to_owned(),
                    input: json!({ "command": "ls" }),
                },
            });

        let mut question = test_app();
        question.state = RunState::AwaitingInteraction;
        question
            .pending_interactions
            .push_back(UiInteractionRequest::Remote {
                id: 1,
                kind: InteractionKind::Question {
                    question: "Ship it?".to_owned(),
                    choices: vec!["yes".to_owned(), "no".to_owned()],
                },
            });

        let mut waiting = test_app();
        waiting.state = RunState::AwaitingInteraction;

        let mut connecting = test_app();
        connecting.state = RunState::Connecting;

        let mut editing = test_app();
        editing.state = RunState::Editing;

        vec![
            (
                "access panel owner",
                access_panel(RemoteAccess::Owner, None, None),
                true,
            ),
            (
                "access panel view grant",
                access_panel(view_grant.clone(), None, None),
                true,
            ),
            (
                "access panel full grant",
                access_panel(full_grant, None, None),
                true,
            ),
            (
                "access panel created token",
                access_panel(RemoteAccess::Owner, Some(created_token), None),
                true,
            ),
            (
                "access panel revoke confirmation",
                access_panel(RemoteAccess::Owner, None, Some("grant".to_owned())),
                true,
            ),
            ("scoped models editor", scoped, false),
            ("durable panel list", durable_list, false),
            ("durable panel detail", durable_detail, false),
            ("model picker", model_picker, false),
            ("theme picker", theme_picker, false),
            ("settings picker", settings_picker, false),
            ("session picker", session_picker, false),
            (
                "branch picker fork",
                branch_picker(BranchPickerKind::Fork),
                false,
            ),
            (
                "branch picker tree",
                branch_picker(BranchPickerKind::Tree),
                false,
            ),
            ("view-only guest", view_only, false),
            ("permission interaction", permission, false),
            ("tab hint", connecting, true),
            ("question interaction", question, false),
            ("waiting without a hint", waiting, false),
            ("editing input", editing, false),
        ]
    }

    fn legacy_prompt_rows(layout: &PromptLayout, rows: usize, width: usize) -> Vec<String> {
        let scroll = layout.cursor_row.saturating_sub(rows.saturating_sub(1));
        let mut lines = Vec::new();
        for visible_row in 0..rows {
            let line_index = scroll + visible_row;
            let Some(line) = layout.lines.get(line_index) else {
                break;
            };
            let label = "";
            let line = sanitize_single_line(line);
            let line_width = display_width(&line);
            let (line, cursor_width) = if line_index == layout.cursor_row {
                legacy_render_prompt_line_with_fake_cursor(&line, layout.cursor_column)
            } else {
                (line, 0)
            };
            let padding = width.saturating_sub(display_width(label) + line_width + cursor_width);
            let content = format!("{label}{line}{}", " ".repeat(padding));
            lines.push(theme::foreground("text", &content));
        }
        lines
    }

    fn legacy_interaction_rows(layout: &PromptLayout, rows: usize, width: usize) -> Vec<String> {
        let scroll = layout.cursor_row.saturating_sub(rows.saturating_sub(1));
        let mut lines = Vec::new();
        for visible_row in 0..rows {
            let line_index = scroll + visible_row;
            let Some(line) = layout.lines.get(line_index) else {
                break;
            };
            let label = if line_index == 0 {
                "? "
            } else if visible_row == 0 && scroll > 0 {
                "↑ "
            } else {
                "  "
            };
            let line = sanitize_single_line(line);
            let line_width = display_width(&line);
            let (line, cursor_width) = if line_index == layout.cursor_row {
                legacy_render_prompt_line_with_fake_cursor(&line, layout.cursor_column)
            } else {
                (line, 0)
            };
            let padding = width.saturating_sub(display_width(label) + line_width + cursor_width);
            lines.push(format!("{label}{line}{}", " ".repeat(padding)));
        }
        lines
    }

    fn legacy_render_prompt_line_with_fake_cursor(
        line: &str,
        cursor_column: usize,
    ) -> (String, usize) {
        let mut rendered = String::with_capacity(line.len() + 16);
        let mut column = 0usize;
        let mut cursor_rendered = false;
        for grapheme in line.graphemes(true) {
            if cursor_rendered || column != cursor_column {
                rendered.push_str(grapheme);
            } else {
                rendered.push_str("\x1b[7m");
                rendered.push_str(grapheme);
                rendered.push_str("\x1b[27m");
                cursor_rendered = true;
            }
            column = column.saturating_add(grapheme.width());
        }
        let mut cursor_width = 0;
        if !cursor_rendered && column == cursor_column {
            rendered.push_str("\x1b[7m \x1b[27m");
            cursor_width = 1;
        }
        (rendered, cursor_width)
    }

    fn legacy_editor_top_border(app: &App, width: usize, hidden_above: usize) -> String {
        let border_token = thinking_theme_token(app.thinking_selection);
        let border = |text: &str| theme::foreground(border_token, text);
        let working_status = match app.state {
            RunState::Running if app.manual_compaction_pending => Some("Compacting context…"),
            RunState::Running => Some("Working…"),
            RunState::Cancelling => Some("Cancelling…"),
            RunState::AwaitingInteraction => Some("Waiting for your reply…"),
            RunState::Connecting => Some("Connecting…"),
            RunState::Uncertain => Some("Turn state uncertain…"),
            _ => None,
        };
        if let Some(working_status) = working_status {
            const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
            let frame = app.spinner_frame % SPINNER.len();
            let spinner = SPINNER[frame];
            let fill = width.saturating_sub(6 + display_width(working_status));
            format!(
                "{}{}{}{}",
                border("── "),
                border(spinner),
                theme::foreground("muted", &format!(" {working_status} ")),
                border(&"─".repeat(fill))
            )
        } else if hidden_above > 0 {
            border(&legacy_scroll_border('↑', hidden_above, width))
        } else {
            border(&"─".repeat(width))
        }
    }

    fn legacy_editor_bottom_border(app: &App, width: usize, hidden_below: usize) -> String {
        let border_token = thinking_theme_token(app.thinking_selection);
        let border = |text: &str| theme::foreground(border_token, text);
        if hidden_below > 0 {
            border(&legacy_scroll_border('↓', hidden_below, width))
        } else {
            border(&"─".repeat(width))
        }
    }

    fn legacy_scroll_border(direction: char, hidden: usize, width: usize) -> String {
        let label = format!(" {direction} {hidden} more ");
        let label_width = display_width(&label);
        if label_width + 2 <= width {
            let left = (width - label_width) / 2;
            format!(
                "{}{}{}",
                "─".repeat(left),
                label,
                "─".repeat(width - left - label_width)
            )
        } else {
            let label = format!("─── {direction} {hidden} more ");
            let remaining = width.saturating_sub(display_width(&label));
            format!("{label}{}", "─".repeat(remaining))
        }
    }

    fn legacy_hint_row(app: &App) -> Option<String> {
        let keymap_keys = app.keymap.current();
        if let Some(panel) = &app.access_panel {
            Some(legacy_access_panel_controls(panel))
        } else {
            match app.state {
                RunState::Editing | RunState::Running | RunState::AwaitingInteraction => None,
                _ => Some(format!(
                    " {} new · {} switch · {} close · Ctrl+W delete word · Esc/q close ",
                    keymap_keys.display_keys(keymap::TAB_NEW),
                    keymap_keys.display_keys(keymap::TAB_NEXT),
                    keymap_keys.display_keys(keymap::TAB_CLOSE),
                )),
            }
        }
    }

    fn legacy_access_panel_controls(panel: &AccessPanel) -> String {
        if panel.revoke_confirmation.is_some() {
            return " y confirm revoke · n cancel · Esc close ".to_owned();
        }
        if panel.created_token.is_some() {
            return " c dismiss visible token · Esc close ".to_owned();
        }
        match &panel.identity {
            RemoteAccess::Owner => {
                " ↑/↓ select · v create view token · f create full token · d revoke · r refresh · Esc close "
                    .to_owned()
            }
            RemoteAccess::Grant {
                permission: RemoteGrantPermission::View,
                ..
            } => " View-only guest · prompts and cancellation disabled · Esc close ".to_owned(),
            RemoteAccess::Grant {
                permission: RemoteGrantPermission::Full,
                ..
            } => " Full-access guest · sharing controls require the owner · Esc close ".to_owned(),
        }
    }

    fn legacy_autocomplete_rows(app: &App, rows: usize, width: usize) -> Vec<String> {
        let mut lines = Vec::new();
        if rows > 0
            && let Some(menu) = &app.prompt_autocomplete_menu
        {
            let visible_items = rows.min(menu.items.len()).min(5);
            let visible_start = menu
                .selected
                .saturating_sub(visible_items / 2)
                .min(menu.items.len().saturating_sub(visible_items));
            for index in (visible_start..menu.items.len()).take(visible_items) {
                let item = &menu.items[index];
                let marker = if index == menu.selected { "›" } else { " " };
                let line = format!(
                    " {marker} {}  {}",
                    sanitize_single_line(&item.label),
                    sanitize_single_line(&item.description)
                );
                let padding = width.saturating_sub(display_width(&line));
                let line = format!("{line}{}", " ".repeat(padding));
                lines.push(if index == menu.selected {
                    theme::foreground("text", &theme::background("selectedBg", &line))
                } else {
                    theme::foreground("muted", &line)
                });
            }
            if rows > visible_items {
                let line = format!("  ({}/{})", menu.selected + 1, menu.items.len());
                lines.push(theme::foreground("muted", &line));
            }
        }
        lines
    }
}
