//! The rows appended after the transcript body.
//!
//! Streamed tool calls, the agent interaction prompt, the pickers and the login panel used to be
//! concatenated into one ANSI string and wrapped together with the cached transcript rows. These
//! builders return the same rows as ratatui lines.
//!
//! Every block keeps the shape its string form had: a separator blank row first, then the content
//! rows, then the blank row its trailing newline left. A blank separator row therefore only has to
//! separate a block from the rows before it, which the previous block's trailing newline already
//! did.

use std::{borrow::Cow, iter, path::Path};

use ratatui::{style::Modifier, text::Line};
use unicode_segmentation::UnicodeSegmentation;

use crate::{
    App, BranchPicker, BranchPickerKind, BranchPickerRow, InteractionKind, LineEditor,
    MODEL_CATALOG_REFRESH_FAILED, ModelScope, PermissionPreset, PickerMouseActivate,
    PickerMouseHits, PickerMousePanel, PickerMouseRow, PickerMouseTarget, SessionPicker,
    SessionPickerItem, SessionScope, SessionSort, TRUST_PICKER_OPTIONS, ThinkingSelection, TreeRow,
    display_width, distinct_model_name, keymap, login, model_picker_identity,
    permission_preset_description, permission_preset_label, sanitize_single_line,
    sanitize_terminal_text, scoped_selection_is_enabled, scoped_selection_label,
    session_picker_item_label, session_picker_item_stats, settings_row_value,
    streaming_arguments_preview, theme, thinking_selection_label, unix_now_ms, widgets::text,
};

/// The rows appended after the transcript body, in the order the ANSI string appended them.
///
/// The document half is cached; the dock half is only present beside a base panel, and that frame
/// already keeps the pickers closed.
pub(crate) fn transcript_overlay(app: &App, width: u16) -> Vec<Line<'static>> {
    let mut lines = transcript_document(app);
    push_dock_blocks(&mut lines, app, width);
    lines
}

/// The rows the transcript document appends after the history: the streamed tool calls and the
/// agent interaction prompt. The pickers and the login panel are not part of the document.
///
/// The rows are built only when the streamed calls or the interaction prompt changed; a frame that
/// repaints the same state copies the cached rows.
pub(crate) fn transcript_document(app: &App) -> Vec<Line<'static>> {
    let key = document_fingerprint(app);
    let mut cache = app.overlay_rows.borrow_mut();
    let cached = cache
        .document
        .as_ref()
        .and_then(|(cached_key, rows)| (*cached_key == key).then(|| rows.clone()));
    if let Some(rows) = cached {
        #[cfg(test)]
        {
            cache.hits += 1;
        }
        return rows;
    }
    let mut rows = Vec::new();
    push_document_blocks(&mut rows, app);
    cache.document = Some((key, rows.clone()));
    rows
}

/// The picker and login rows the dock fixes between the transcript and the editor, so opening a
/// picker does not put it inside the rows the transcript scrolls, with the picker rows a mouse
/// event in the dock can hit.
pub(crate) fn transcript_dock(
    app: &App,
    width: u16,
    output_width: usize,
) -> (Vec<Line<'static>>, DockPickerRows) {
    let key = dock_fingerprint(app, width, output_width);
    let mut cache = app.overlay_rows.borrow_mut();
    let cached = cache.dock.as_ref().and_then(|(cached_key, rows, hits)| {
        (*cached_key == key).then(|| (rows.clone(), hits.clone()))
    });
    if let Some((rows, hits)) = cached {
        #[cfg(test)]
        {
            cache.hits += 1;
        }
        return (rows, hits);
    }
    let (rows, hits) = dock_rows(app, width, output_width);
    cache.dock = Some((key, rows.clone(), hits.clone()));
    (rows, hits)
}

/// Builds the dock rows and their mouse hits from the live picker state.
fn dock_rows(app: &App, width: u16, output_width: usize) -> (Vec<Line<'static>>, DockPickerRows) {
    let mut lines = Vec::new();
    let rows = push_dock_blocks(&mut lines, app, width);
    wrap_dock_rows(&lines, rows, output_width)
}

/// The dock rows a picker paints and the rows a mouse press selects an item on, in dock rows.
#[derive(Clone, Debug, Default)]
pub(crate) struct DockPickerRows {
    /// The dock row span of every shown picker panel.
    panels: Vec<(std::ops::Range<usize>, PickerMouseTarget)>,
    /// The dock row of every selectable item row, with the picker row it stands for.
    items: Vec<(usize, PickerMouseRow)>,
}

impl DockPickerRows {
    /// The hits as screen rows, dropping the rows the dock clipped off its bottom.
    ///
    /// `start_row` is the screen row the dock's first row paints on and `rows` the rows it has
    /// room for.
    pub(crate) fn screen_hits(&self, start_row: usize, rows: usize) -> PickerMouseHits {
        let screen_row = |dock_row: usize| {
            if dock_row >= rows {
                return None;
            }
            u16::try_from(start_row.checked_add(dock_row)?).ok()
        };
        let panel = |range: &std::ops::Range<usize>| {
            let last = range.end.checked_sub(1)?.min(rows.checked_sub(1)?);
            if range.start > last {
                return None;
            }
            Some((screen_row(range.start)?, screen_row(last)?))
        };
        PickerMouseHits {
            panels: self
                .panels
                .iter()
                .filter_map(|(range, target)| {
                    let (first, last) = panel(range)?;
                    Some(PickerMousePanel {
                        first,
                        last,
                        target: *target,
                    })
                })
                .collect(),
            items: self
                .items
                .iter()
                .filter_map(|(dock_row, row)| Some((screen_row(*dock_row)?, *row)))
                .collect(),
        }
    }
}

/// The dock rows as the frame wraps them, with every hit moved to the row it paints on.
///
/// The wrapping is `overlay_lines`: the dock's leading separator row is dropped and every row is
/// wrapped on its own, so a panel taller than the terminal keeps its first rows.
fn wrap_dock_rows(
    lines: &[Line<'static>],
    rows: DockPickerRows,
    output_width: usize,
) -> (Vec<Line<'static>>, DockPickerRows) {
    let (wrapped, starts) = crate::overlay_rows_starts(lines, output_width);
    let start_of = |dock_row: usize| starts.get(dock_row).copied();
    let end_of = |dock_row: usize| starts.get(dock_row + 1).copied().unwrap_or(wrapped.len());
    let panels = rows
        .panels
        .iter()
        .filter_map(|(range, target)| {
            let first = start_of(range.start)?;
            let last = end_of(range.end.checked_sub(1)?);
            (first < last).then_some((first..last, *target))
        })
        .collect();
    let items = rows
        .items
        .iter()
        .filter_map(|(dock_row, row)| Some((start_of(*dock_row)?, *row)))
        .collect();
    (wrapped, DockPickerRows { panels, items })
}

/// A running FNV-1a fingerprint of the live state one overlay build reads.
///
/// The fingerprint is compared between frames, so it has to be cheap; it never has to be
/// cryptographic. Every builder input is folded in, so a change the fingerprint misses would leave
/// stale rows on screen.
struct OverlayFingerprint(u64);

impl OverlayFingerprint {
    fn new() -> Self {
        Self(crate::FINGERPRINT_OFFSET)
    }

    fn len(self, value: usize) -> Self {
        Self(crate::fingerprint_len(self.0, value))
    }

    fn bytes(self, value: &[u8]) -> Self {
        Self(crate::fingerprint_bytes(self.0, value))
    }

    fn str(self, value: &str) -> Self {
        self.len(value.len()).bytes(value.as_bytes())
    }

    fn bool(self, value: bool) -> Self {
        self.len(usize::from(value))
    }

    fn u64(self, value: u64) -> Self {
        self.bytes(&value.to_le_bytes())
    }

    fn opt_u64(self, value: Option<u64>) -> Self {
        match value {
            Some(value) => self.bool(true).u64(value),
            None => self.bool(false),
        }
    }

    fn opt_str(self, value: Option<&str>) -> Self {
        match value {
            Some(value) => self.bool(true).str(value),
            None => self.bool(false),
        }
    }

    fn path(self, value: &Path) -> Self {
        self.str(&value.to_string_lossy())
    }

    fn opt_path(self, value: Option<&Path>) -> Self {
        match value {
            Some(value) => self.bool(true).path(value),
            None => self.bool(false),
        }
    }

    fn finish(self) -> u64 {
        self.0
    }
}

fn fingerprint_autocomplete_item(
    f: OverlayFingerprint,
    item: &crate::PromptAutocompleteItem,
) -> OverlayFingerprint {
    f.str(&item.value)
        .str(&item.label)
        .str(&item.description)
        .bool(item.is_directory)
}

fn fingerprint_session_item(f: OverlayFingerprint, item: &SessionPickerItem) -> OverlayFingerprint {
    f.str(&item.id.to_string())
        .str(&item.name)
        .opt_str(item.display_name.as_deref())
        .len(item.entries)
        .opt_path(item.cwd.as_deref())
        .opt_u64(item.last_message_at_ms)
        .opt_path(item.path.as_deref())
}

fn fingerprint_session_picker(f: OverlayFingerprint, picker: &SessionPicker) -> OverlayFingerprint {
    let mut f = f.len(picker.items.len());
    for item in &picker.items {
        f = fingerprint_session_item(f, item);
    }
    f = f
        .str(&picker.query.query)
        .len(picker.query.cursor)
        .len(match picker.scope {
            SessionScope::All => 0,
            SessionScope::Current => 1,
        })
        .len(match picker.sort {
            SessionSort::Recent => 0,
            SessionSort::Name => 1,
        })
        .bool(picker.named_only)
        .bool(picker.show_path)
        .opt_str(picker.pending_delete.map(|id| id.to_string()).as_deref())
        .opt_str(picker.current_session.map(|id| id.to_string()).as_deref())
        .opt_path(picker.current_dir.as_deref());
    match &picker.rename {
        Some(rename) => f
            .str(&rename.session_id.to_string())
            .str(&rename.name)
            .len(rename.cursor),
        None => f.bool(false),
    }
}

fn fingerprint_tree_row(f: OverlayFingerprint, row: &TreeRow) -> OverlayFingerprint {
    let mut f = f
        .str(&row.prefix)
        .str(row.fold_marker)
        .bool(row.on_active_path)
        .opt_str(row.label.as_deref())
        .opt_str(row.label_timestamp.as_deref());
    for run in &row.content {
        f = f.str(&run.text).opt_str(run.foreground);
    }
    f
}

fn fingerprint_branch_item(
    f: OverlayFingerprint,
    item: &crate::BranchPickerItem,
) -> OverlayFingerprint {
    let f = f
        .opt_str(item.prompt.as_deref())
        .opt_str(item.entry_id.map(|id| id.to_string()).as_deref())
        .len(match item.point {
            crate::BranchPoint::Current => 0,
            crate::BranchPoint::At(None) => 1,
            crate::BranchPoint::At(Some(_)) => 2,
        });
    let f = match item.point {
        crate::BranchPoint::At(Some(id)) => f.str(&id.to_string()),
        _ => f,
    };
    match &item.row {
        BranchPickerRow::Fork(message) => f.bool(true).str(message),
        BranchPickerRow::Tree(row) => fingerprint_tree_row(f.bool(false), row),
    }
}

fn fingerprint_branch_picker(f: OverlayFingerprint, picker: &BranchPicker) -> OverlayFingerprint {
    let mut f = f
        .len(match picker.kind {
            BranchPickerKind::Fork => 0,
            BranchPickerKind::Tree => 1,
        })
        .len(picker.selected)
        .len(picker.items.len());
    for item in &picker.items {
        f = fingerprint_branch_item(f, item);
    }
    if let Some(tree) = &picker.tree {
        f = f
            .str(tree.filter.status_label())
            .bool(tree.show_label_timestamps)
            .str(&tree.search_query.query)
            .len(tree.search_query.cursor);
    }
    f
}

fn fingerprint_trust_picker(
    f: OverlayFingerprint,
    picker: &crate::TrustPicker,
) -> OverlayFingerprint {
    let mut f = f
        .path(&picker.workspace)
        .bool(picker.session_trusted)
        .len(picker.selected)
        .str(trust_saved_decision_label(picker));
    for plugin in &picker.plugins {
        f = f.str(&plugin.name).bool(plugin.trusted);
    }
    f
}

fn document_fingerprint(app: &App) -> u64 {
    let keymap = app.keymap.current();
    let mut f = OverlayFingerprint::new()
        .bool(app.access_panel.is_some())
        .bool(app.durable_panel.is_some())
        .bool(app.show_streaming_tool_details)
        .str(&keymap.display_keys(keymap::TOOLS_EXPAND))
        .str(&theme::active_name())
        .len(app.streaming_tool_calls.len());
    for (index, call) in &app.streaming_tool_calls {
        f = f.len(*index).str(&call.name).str(&call.arguments);
    }
    f = f
        .bool(app.current_interaction().is_some())
        .len(app.interaction_choice);
    if let Some(request) = app.current_interaction() {
        match request.kind() {
            InteractionKind::Question { question, choices } => {
                f = f.len(0).str(question).len(choices.len());
                for choice in choices {
                    f = f.str(choice);
                }
            }
            InteractionKind::Permission { tool_name, input } => {
                let input = serde_json::to_string(input).unwrap_or_default();
                f = f.len(1).str(tool_name).str(&input);
            }
            InteractionKind::PlanApproval { plan } => {
                f = f.len(2).str(plan);
            }
        }
    }
    f.finish()
}

/// The fingerprint of every input the dock rows read, one section per picker.
fn dock_fingerprint(app: &App, width: u16, output_width: usize) -> u64 {
    let mut f = OverlayFingerprint::new()
        .len(usize::from(width))
        .len(output_width)
        .u64(app.keymap.revision())
        .str(&theme::active_name());
    f = fingerprint_dock_thinking_picker(f, app);
    f = fingerprint_dock_theme_picker(f, app);
    f = fingerprint_dock_permission_preset_picker(f, app);
    f = fingerprint_dock_session_picker(f, app);
    f = fingerprint_dock_branch_picker(f, app);
    f = fingerprint_dock_tree_label_edit(f, app);
    f = fingerprint_dock_settings_picker(f, app);
    f = fingerprint_dock_trust_picker(f, app);
    f = fingerprint_dock_model_picker(f, app);
    f = fingerprint_dock_scoped_models_editor(f, app);
    f = fingerprint_dock_login_panel(f, app);
    f.finish()
}

fn fingerprint_dock_thinking_picker(f: OverlayFingerprint, app: &App) -> OverlayFingerprint {
    match &app.thinking_picker {
        Some(picker) => {
            let mut f = f.bool(true).len(picker.selected).len(picker.items.len());
            for item in &picker.items {
                f = fingerprint_autocomplete_item(f, item);
            }
            f.str(thinking_selection_label(app.thinking_selection))
        }
        None => f.bool(false),
    }
}

fn fingerprint_dock_theme_picker(f: OverlayFingerprint, app: &App) -> OverlayFingerprint {
    match &app.theme_picker {
        Some(picker) => {
            let mut f = f.bool(true).len(picker.selected).len(picker.items.len());
            for item in &picker.items {
                f = f.str(item);
            }
            f.str(&theme::active_setting())
        }
        None => f.bool(false),
    }
}

fn fingerprint_dock_permission_preset_picker(
    f: OverlayFingerprint,
    app: &App,
) -> OverlayFingerprint {
    match &app.permission_preset_picker {
        Some(picker) => f.bool(true).len(picker.selected).str(
            app.permission_preset
                .map(permission_preset_label)
                .unwrap_or_default(),
        ),
        None => f.bool(false),
    }
}

fn fingerprint_dock_session_picker(f: OverlayFingerprint, app: &App) -> OverlayFingerprint {
    match &app.session_picker {
        Some(picker) => fingerprint_session_picker(f.bool(true), picker)
            // The row ages change on a minute boundary.
            .u64(unix_now_ms() / 60_000),
        None => f.bool(false),
    }
}

fn fingerprint_dock_branch_picker(f: OverlayFingerprint, app: &App) -> OverlayFingerprint {
    match &app.branch_picker {
        Some(picker) => fingerprint_branch_picker(f.bool(true), picker),
        None => f.bool(false),
    }
}

fn fingerprint_dock_tree_label_edit(f: OverlayFingerprint, app: &App) -> OverlayFingerprint {
    let f = f.bool(app.tree_label_edit.is_some());
    match &app.tree_label_edit {
        Some(editor) => f
            .str(&editor.target.to_string())
            .str(&editor.text)
            .len(editor.cursor),
        None => f,
    }
}

fn fingerprint_dock_settings_picker(f: OverlayFingerprint, app: &App) -> OverlayFingerprint {
    match &app.settings_picker {
        // The settings list never shows together with the pickers it opens.
        Some(picker)
            if app.model_picker.is_none()
                && app.theme_picker.is_none()
                && app.thinking_picker.is_none() =>
        {
            let mut f = f.bool(true).len(picker.items.len()).len(picker.selected);
            for row in &picker.items {
                f = f
                    .str(row.label())
                    .str(&crate::settings_row_value(app, *row));
            }
            f
        }
        _ => f.bool(false),
    }
}

fn fingerprint_dock_trust_picker(f: OverlayFingerprint, app: &App) -> OverlayFingerprint {
    match &app.trust_picker {
        Some(picker) => fingerprint_trust_picker(f.bool(true), picker),
        None => f.bool(false),
    }
}

fn fingerprint_dock_model_picker(f: OverlayFingerprint, app: &App) -> OverlayFingerprint {
    match &app.model_picker {
        Some(picker) => {
            let mut f = f
                .bool(true)
                .len(picker.selected)
                .len(picker.items.len())
                .str(&picker.query.query)
                .len(picker.query.cursor)
                .len(match app.model_picker_scope {
                    ModelScope::All => 0,
                    ModelScope::Scoped => 1,
                })
                .bool(app.scoped_models.is_empty())
                .opt_str(app.current_model_value.as_deref())
                .opt_str(app.default_model_value.as_deref())
                .bool(app.model_catalog_refresh.is_some())
                .str(&app.status)
                .len(picker.filtered.len());
            for index in &picker.filtered {
                f = f.len(*index);
            }
            for item in &picker.items {
                f = fingerprint_autocomplete_item(f, item);
            }
            f
        }
        None => f.bool(false),
    }
}

fn fingerprint_dock_scoped_models_editor(f: OverlayFingerprint, app: &App) -> OverlayFingerprint {
    match &app.scoped_models_editor {
        Some(editor) => {
            let mut f = f.bool(true).len(editor.selected).len(editor.items.len());
            for item in &editor.items {
                f = f
                    .str(&item.key)
                    .str(&item.provider)
                    .str(&item.model_id)
                    .str(&item.name)
                    .bool(item.current);
            }
            match &editor.enabled_ids {
                Some(ids) => {
                    f = f.bool(true).len(ids.len());
                    for id in ids {
                        f = f.str(id);
                    }
                    f
                }
                None => f.bool(false),
            }
        }
        None => f.bool(false),
    }
}

fn fingerprint_dock_login_panel(f: OverlayFingerprint, app: &App) -> OverlayFingerprint {
    match &app.login {
        Some(login) => f.bool(true).u64(login.panel_fingerprint()),
        None => f.bool(false),
    }
}

/// Appends the rows that stay in the scrolling document.
fn push_document_blocks(lines: &mut Vec<Line<'static>>, app: &App) {
    // An open access or durable panel replaces the transcript body and takes over the rows below
    // it, so the streamed calls and the interaction prompt are not shown with it.
    if app.access_panel.is_none() && app.durable_panel.is_none() {
        push_block(lines, streaming_tool_calls(app));
        push_block(lines, interaction(app));
    }
}

/// Appends the rows the dock pins above the editor, recording the rows a mouse event can hit.
fn push_dock_blocks(lines: &mut Vec<Line<'static>>, app: &App, width: u16) -> DockPickerRows {
    let mut rows = DockPickerRows::default();
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Thinking,
        PickerMouseActivate::Select,
        thinking_picker_block(app, width),
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Theme,
        PickerMouseActivate::Select,
        theme_picker_block(app, width),
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Permissions,
        PickerMouseActivate::Select,
        permissions_picker_block(app, width),
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Session,
        PickerMouseActivate::Select,
        session_picker_block(app, width),
    );
    let branch = match app.branch_picker.as_ref().map(|picker| picker.kind) {
        Some(BranchPickerKind::Fork) => PickerMouseTarget::Fork,
        _ => PickerMouseTarget::Tree,
    };
    push_picker_block(
        lines,
        &mut rows,
        branch,
        PickerMouseActivate::Confirm,
        branch_picker_block(app, width),
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Settings,
        PickerMouseActivate::Toggle,
        settings_picker_block(app, width),
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Trust,
        PickerMouseActivate::Select,
        trust_picker_block(app, width),
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::Model,
        PickerMouseActivate::Select,
        model_picker_block(app, width),
    );
    push_picker_block(
        lines,
        &mut rows,
        PickerMouseTarget::ScopedModels,
        PickerMouseActivate::Toggle,
        scoped_models_editor_block(app, width),
    );
    push_block(lines, login_panel(app));
    rows
}

/// One picker's rows and the row each of its selectable items paints on.
#[derive(Debug, Default)]
struct PickerBlock {
    rows: Vec<Line<'static>>,
    /// The `rows` index of every selectable row, with the item it selects.
    items: Vec<(usize, usize)>,
}

impl PickerBlock {
    fn new(rows: impl IntoIterator<Item = Line<'static>>) -> Self {
        Self {
            rows: rows.into_iter().collect(),
            items: Vec::new(),
        }
    }

    fn push(&mut self, row: Line<'static>) {
        self.rows.push(row);
    }

    fn extend(&mut self, rows: impl IntoIterator<Item = Line<'static>>) {
        self.rows.extend(rows);
    }

    /// Appends `rows` as the selectable rows of `item`.
    fn push_item(&mut self, rows: impl IntoIterator<Item = Line<'static>>, item: usize) {
        for row in rows {
            self.items.push((self.rows.len(), item));
            self.rows.push(row);
        }
    }
}

/// Appends one framed picker block and records the row span of its panel and of its items.
fn push_picker_block(
    lines: &mut Vec<Line<'static>>,
    rows: &mut DockPickerRows,
    target: PickerMouseTarget,
    activate: PickerMouseActivate,
    picker: PickerBlock,
) {
    if picker.rows.is_empty() {
        return;
    }
    // `push_block` keeps the first block's leading separator row and drops it for every later
    // block, so the picker's first row lands one row lower in an empty dock.
    let first_row = lines.len() + usize::from(lines.is_empty());
    rows.panels
        .push((first_row..first_row + picker.rows.len(), target));
    rows.items.extend(picker.items.iter().map(|(offset, item)| {
        (
            first_row + offset,
            PickerMouseRow {
                target,
                item: *item,
                activate,
            },
        )
    }));
    push_block(lines, block(picker.rows));
}

/// Appends the rows of one block, leaving out its leading separator blank row once rows are
/// already present.
fn push_block(lines: &mut Vec<Line<'static>>, block: Vec<Line<'static>>) {
    let skip = usize::from(!lines.is_empty());
    lines.extend(block.into_iter().skip(skip));
}

/// `rows` framed by the separator blank row and the blank row of the block's trailing newline.
fn block(rows: impl IntoIterator<Item = Line<'static>>) -> Vec<Line<'static>> {
    let rows = rows.into_iter().collect::<Vec<_>>();
    if rows.is_empty() {
        return Vec::new();
    }
    iter::once(blank_row())
        .chain(rows)
        .chain(iter::once(blank_row()))
        .collect()
}

/// A row that paints nothing, like the empty lines the overlay newlines wrapped into.
fn blank_row() -> Line<'static> {
    text::line(Vec::new())
}

/// The picker header row over a block title.
fn header_row(title: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("accent"), title)])
}

/// A row in the theme's muted foreground.
fn muted_row(content: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("muted"), content)])
}

/// A row in the theme's dim foreground, the color pi paints a picker's description and hint.
fn dim_row(content: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("dim"), content)])
}

/// A row in the theme's warning foreground.
fn warning_row(content: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("warning"), content)])
}

/// A row in the theme's error foreground.
fn error_row(content: impl Into<Cow<'static, str>>) -> Line<'static> {
    text::line(vec![text::span(theme::fg("error"), content)])
}

/// One step of a picker footer hint: the actions that run it and the word that names it.
type PickerHint = (&'static [&'static str], &'static str);

/// The text of one hint row from the key set and the word of every step, ` · `-joined.
fn hint_steps_text(steps: impl IntoIterator<Item = (String, &'static str)>) -> String {
    steps
        .into_iter()
        .map(|(keys, label)| {
            if keys.is_empty() {
                label.to_owned()
            } else {
                format!("{keys} {label}")
            }
        })
        .collect::<Vec<_>>()
        .join(" · ")
}

/// The text of a picker footer row: `  {keys} {label} · …`, with every key set taken from the
/// current keymap so an override reaches the hint without a second string.
fn hint_content(app: &App, hints: &[PickerHint]) -> String {
    let keymap = app.keymap.current();
    let steps = hints.iter().map(|(actions, label)| {
        let keys = actions
            .iter()
            .map(|action| primary_display_keys(&keymap, action))
            .collect::<Vec<_>>()
            .join("/");
        (keys, *label)
    });
    format!("  {}", hint_steps_text(steps))
}

/// One dim picker footer row, clipped to `width` so a narrow terminal never wraps a hint into
/// the rows above it.
fn hint_row(app: &App, width: u16, hints: &[PickerHint]) -> Line<'static> {
    muted_row(text::clip_text(
        &hint_content(app, hints),
        usize::from(width.max(1)),
    ))
}

/// The key a footer hint names for `action`: the primary binding, because every alternate stays
/// in `/hotkeys`, where the row has the width for it.
fn primary_display_keys(keymap: &keymap::Keymap, action: &str) -> String {
    keymap
        .display_keys(action)
        .split(" / ")
        .next()
        .unwrap_or_default()
        .to_owned()
}

/// The label column pi's select list uses before the description column.
const SELECT_LABEL_WIDTH: usize = 32;
/// Rows wider than this show the description column two spaces after the label column.
const SELECT_DESCRIPTION_MIN_WIDTH: usize = 40;
/// The cursor pi's select lists paint in front of the selected row.
const SELECT_CURSOR: &str = "→ ";

/// The visible text of one select-list row: `{cursor} label` when selected, `  label` otherwise,
/// with the label in a fixed column and the description in a second column for wide rows.
///
/// The label and the finished row are clipped to `width`, so an item always paints one row.
fn select_row_content(
    cursor: &str,
    label: &str,
    description: &str,
    selected: bool,
    width: u16,
) -> String {
    let width = usize::from(width.max(1));
    let prefix = if selected { cursor } else { "  " };
    let label_width = SELECT_LABEL_WIDTH.min(width.saturating_sub(display_width(prefix)));
    let label = text::clip_text(label, label_width);
    let mut content = format!(
        "{prefix}{label}{}",
        " ".repeat(label_width.saturating_sub(display_width(&label)))
    );
    if width > SELECT_DESCRIPTION_MIN_WIDTH && !description.is_empty() {
        content.push_str("  ");
        content.push_str(description);
    }
    text::clip_text(&content, width)
}

/// One picker item row in pi's select-list format.
///
/// The selected background covers the padding up to `width`, because the ANSI builder padded
/// inside the styled segment.
fn select_row(label: &str, description: &str, selected: bool, width: u16) -> Line<'static> {
    select_row_with_cursor(SELECT_CURSOR, label, description, selected, width)
}

/// One picker item row whose list paints a cursor other than the select list's `→ `.
fn select_row_with_cursor(
    cursor: &str,
    label: &str,
    description: &str,
    selected: bool,
    width: u16,
) -> Line<'static> {
    let content = select_row_content(cursor, label, description, selected, width);
    let style = if selected {
        theme::style(Some("text"), Some("selectedBg"))
    } else {
        theme::fg("muted")
    };
    let line = text::line(vec![text::span(style, content)]);
    if selected {
        text::pad(line, width.max(1))
    } else {
        line
    }
}

/// `content` as one row per newline, each row carrying `style`; a span never carries a line break.
fn styled_rows(style: ratatui::style::Style, content: &str) -> Vec<Line<'static>> {
    content
        .split('\n')
        .map(|row| text::line(vec![text::span(style, row.to_owned())]))
        .collect()
}

/// Rows that carry no theme color, as the interaction prompt text was appended.
fn plain_rows(content: &str) -> Vec<Line<'static>> {
    styled_rows(theme::style(None, None), content)
}

fn streaming_tool_calls(app: &App) -> Vec<Line<'static>> {
    let title_style = theme::style(Some("toolTitle"), Some("toolPendingBg"));
    let details_key = app.keymap.current().display_keys(keymap::TOOLS_EXPAND);
    let mut rows = Vec::new();
    for call in app.streaming_tool_calls.values() {
        if !rows.is_empty() {
            rows.push(blank_row());
        }
        let name = sanitize_terminal_text(&call.name);
        if app.show_streaming_tool_details {
            rows.push(text::line(vec![text::span(
                title_style,
                format!("[preparing tool] {name} · Hide details ({details_key})"),
            )]));
            let arguments = streaming_arguments_preview(&call.arguments);
            rows.extend(styled_rows(
                theme::style(Some("toolOutput"), Some("toolPendingBg")),
                &sanitize_terminal_text(&arguments),
            ));
        } else {
            rows.push(text::line(vec![text::span(
                title_style,
                format!("[preparing tool] {name} · Show details ({details_key})"),
            )]));
        }
    }
    block(rows)
}

fn interaction(app: &App) -> Vec<Line<'static>> {
    let Some(request) = app.current_interaction() else {
        return Vec::new();
    };
    let mut rows = vec![text::line(vec![text::plain("── Agent interaction ──")])];
    match request.kind() {
        InteractionKind::Question { question, choices } => {
            rows.extend(plain_rows(&sanitize_terminal_text(question)));
            for (index, choice) in choices.iter().enumerate() {
                let marker = if index == app.interaction_choice {
                    "›"
                } else {
                    " "
                };
                rows.push(text::line(vec![text::plain(format!(
                    " {marker} {}. {}",
                    index + 1,
                    sanitize_terminal_text(choice)
                ))]));
            }
            rows.push(text::line(vec![text::plain(
                "Type a custom answer · Shift+Enter for a new line · Enter to answer.",
            )]));
        }
        InteractionKind::Permission { tool_name, input } => {
            let input = serde_json::to_string_pretty(&input).unwrap_or_else(|_| "{}".to_owned());
            rows.extend(plain_rows(&format!(
                "Allow tool {} with input:",
                sanitize_terminal_text(tool_name)
            )));
            rows.extend(plain_rows(&sanitize_terminal_text(&input)));
            for (index, choice) in ["Allow once", "Allow session", "Deny"].iter().enumerate() {
                let marker = if index == app.interaction_choice {
                    "›"
                } else {
                    " "
                };
                rows.push(text::line(vec![text::plain(format!(" {marker} {choice}"))]));
            }
            rows.push(text::line(vec![text::plain(
                "Press a/s/d or ↑/↓ and Enter.",
            )]));
        }
        InteractionKind::PlanApproval { plan } => {
            rows.extend(plain_rows(&sanitize_terminal_text(plan)));
            for (index, (_, label)) in crate::PLAN_APPROVAL_CHOICES.iter().enumerate() {
                let marker = if index == app.interaction_choice {
                    "›"
                } else {
                    " "
                };
                rows.push(text::line(vec![text::plain(format!(
                    " {marker} {}. {label}",
                    index + 1
                ))]));
            }
            rows.push(text::line(vec![text::plain("Press 1-4 or ↑/↓ and Enter.")]));
        }
    }
    block(rows)
}

/// pi's one-line description for a thinking level, shown beside the level in the picker.
fn thinking_level_description(level: &str) -> &'static str {
    match level {
        "off" => "No reasoning",
        "minimal" => "Very brief reasoning (~1k tokens)",
        "low" => "Light reasoning (~2k tokens)",
        "medium" => "Moderate reasoning (~8k tokens)",
        "high" => "Deep reasoning (~16k tokens)",
        "xhigh" => "Extra-high reasoning (~32k tokens)",
        "max" => "Maximum reasoning",
        _ => "",
    }
}

/// The thinking picker footer: walk the levels, apply one, leave.
fn thinking_picker_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "apply"),
        (&[keymap::SELECT_CANCEL], "cancel"),
    ]
}

#[cfg(test)]
fn thinking_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(thinking_picker_block(app, width).rows)
}

fn thinking_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.thinking_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([header_row("── Thinking level ──")]);
    let current = match app.thinking_selection {
        ThinkingSelection::Unspecified => None,
        selection => Some(thinking_selection_label(selection)),
    };
    for (index, item) in picker.items.iter().enumerate() {
        let description = thinking_level_description(&item.value);
        let description = if current == Some(item.value.as_str()) {
            if description.is_empty() {
                "current".to_owned()
            } else {
                format!("{description} · current")
            }
        } else {
            description.to_owned()
        };
        rows.push_item(
            [select_row(
                &item.value,
                &description,
                index == picker.selected,
                width,
            )],
            index,
        );
    }
    rows.push(hint_row(app, width, &thinking_picker_hints()));
    rows
}

/// The permission preset picker footer: move, apply, close.
fn permissions_picker_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "apply"),
        (&[keymap::SELECT_CANCEL], "close"),
    ]
}

fn permissions_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.permission_preset_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([header_row("── Permissions ──")]);
    for (index, preset) in PermissionPreset::ALL.iter().enumerate() {
        let mut description = permission_preset_description(*preset).to_owned();
        if app.permission_preset == Some(*preset) {
            description = format!("current · {description}");
        }
        rows.push_item(
            [select_row(
                permission_preset_label(*preset),
                &description,
                index == picker.selected,
                width,
            )],
            index,
        );
    }
    rows.push(hint_row(app, width, &permissions_picker_hints()));
    rows
}

/// The theme picker footer: preview a theme, save it, leave.
fn theme_picker_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "preview"),
        (&[keymap::SELECT_CONFIRM], "save"),
        (&[keymap::SELECT_CANCEL], "cancel"),
    ]
}

#[cfg(test)]
fn theme_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(theme_picker_block(app, width).rows)
}

fn theme_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.theme_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([header_row("── Theme ──")]);
    for (index, setting) in picker.items.iter().enumerate() {
        let described = theme::describe_setting(setting);
        let description = if setting == &theme::active_setting() {
            format!("saved · {described}")
        } else {
            described
        };
        rows.push_item(
            [select_row(
                setting,
                &description,
                index == picker.selected,
                width,
            )],
            index,
        );
    }
    rows.push(hint_row(app, width, &theme_picker_hints()));
    rows
}

/// One painted run of a picker row: the text and the theme tokens and weight it prints with.
#[derive(Clone)]
struct RowRun {
    text: String,
    foreground: Option<&'static str>,
    background: Option<&'static str>,
    bold: bool,
    /// The reverse-video block that marks a query row's cursor.
    reversed: bool,
}

/// One run in `foreground`, with no band behind it and no bold text.
fn row_run(foreground: Option<&'static str>, text: impl Into<String>) -> RowRun {
    RowRun {
        text: text.into(),
        foreground,
        background: None,
        bold: false,
        reversed: false,
    }
}

/// The columns `runs` paint.
fn runs_width(runs: &[RowRun]) -> usize {
    runs.iter().map(|run| display_width(&run.text)).sum()
}

/// `runs` cut to `width` columns, so one row never wraps into the row below it.
fn clip_runs(runs: impl IntoIterator<Item = RowRun>, width: usize) -> Vec<RowRun> {
    let mut remaining = width;
    let mut clipped = Vec::new();
    for mut run in runs {
        if remaining == 0 {
            break;
        }
        let text = text::clip_text(&run.text, remaining);
        remaining -= display_width(&text);
        run.text = text;
        if !run.text.is_empty() {
            clipped.push(run);
        }
    }
    clipped
}

/// The prompt pi's `Input` puts in front of an editable query line.
const QUERY_PROMPT: &str = "> ";

/// The visible window of a query line: the text before the cursor, the grapheme under it (or the
/// space past the end), and the text after it, panned so the cursor stays inside `width`.
fn query_line_window(line: &LineEditor, width: usize) -> (String, String, String) {
    // Sanitise grapheme by grapheme so the query's grapheme cursor still indexes the painted text.
    let graphemes = line
        .query
        .graphemes(true)
        .map(sanitize_single_line)
        .collect::<Vec<_>>();
    let cursor = line.cursor.min(graphemes.len());
    let total = graphemes
        .iter()
        .map(|grapheme| display_width(grapheme))
        .sum::<usize>();
    let (start, visible_width) = if total < width {
        (0, width)
    } else {
        // Past the end the cursor needs a column of its own, so the text takes one less.
        let scroll_width = if cursor == graphemes.len() {
            width.saturating_sub(1)
        } else {
            width
        };
        let cursor_col = graphemes[..cursor]
            .iter()
            .map(|grapheme| display_width(grapheme))
            .sum::<usize>();
        let half = scroll_width / 2;
        let start = if scroll_width == 0 {
            0
        } else if cursor_col < half {
            0
        } else if cursor_col > total - half {
            total - scroll_width
        } else {
            cursor_col - half
        };
        (start, scroll_width)
    };
    let end_col = start + visible_width;
    let mut before = String::new();
    let mut at = String::new();
    let mut after = String::new();
    let mut column = 0;
    for (index, grapheme) in graphemes.iter().enumerate() {
        let grapheme_width = display_width(grapheme);
        let next = column + grapheme_width;
        if next <= start {
            column = next;
            continue;
        }
        if column >= end_col {
            break;
        }
        if index == cursor {
            at.push_str(grapheme);
        } else if index < cursor {
            before.push_str(grapheme);
        } else {
            after.push_str(grapheme);
        }
        column = next;
    }
    if at.is_empty() {
        at = " ".to_owned();
    }
    (before, at, after)
}

/// One editable query row: pi's `> ` prompt, the query at its real cursor, and the
/// reverse-video cursor block, panned and clipped to one row.
fn query_row_runs(line: &LineEditor, width: u16, cursor_visible: bool) -> Vec<RowRun> {
    let width = usize::from(width.max(1));
    let prompt = text::clip_text(QUERY_PROMPT, width);
    let available = width.saturating_sub(display_width(&prompt));
    let (before, at, after) = query_line_window(line, available);
    let mut cursor = row_run(None, at);
    cursor.reversed = cursor_visible;
    clip_runs(
        [
            row_run(Some("muted"), prompt),
            row_run(None, before),
            cursor,
            row_run(None, after),
        ],
        width,
    )
}

/// The `selectedBg` band pi paints behind the selected row: every run of the row takes it.
fn band_runs(runs: &mut [RowRun]) {
    for run in runs {
        run.background = Some("selectedBg");
    }
}

/// One session picker row from its runs.
fn runs_row(runs: Vec<RowRun>) -> Line<'static> {
    text::line(
        runs.into_iter()
            .map(|run| {
                let style = theme::style(run.foreground, run.background);
                let style = if run.bold {
                    style.add_modifier(Modifier::BOLD)
                } else {
                    style
                };
                let style = if run.reversed {
                    style.add_modifier(Modifier::REVERSED)
                } else {
                    style
                };
                text::span(style, run.text)
            })
            .collect(),
    )
}

/// The title pi writes over the session list; the scope is named here instead of in the rows.
fn session_picker_title(picker: &SessionPicker) -> &'static str {
    match picker.scope {
        SessionScope::Current => "Resume Session (Current Folder)",
        SessionScope::All => "Resume Session (All)",
    }
}

/// The right half of the header: the scope indicator, the name filter, and the sort, each in the
/// accent colour while it is the active choice.
fn session_picker_status_runs(picker: &SessionPicker) -> Vec<RowRun> {
    let active = |text: &str| row_run(Some("accent"), text);
    let inactive = |text: &str| row_run(Some("muted"), text);
    let mut runs = match picker.scope {
        SessionScope::Current => vec![active("◉ Current Folder"), inactive(" | ○ All")],
        SessionScope::All => vec![inactive("○ Current Folder | "), active("◉ All")],
    };
    let name = if picker.named_only { "Named" } else { "All" };
    runs.push(row_run(None, "  "));
    runs.push(inactive("Name: "));
    runs.push(active(name));
    runs.push(row_run(None, "  "));
    runs.push(inactive("Sort: "));
    runs.push(active(picker.sort.label()));
    runs
}

/// The picker's first row: pi's title on the left and its status pushed to the right edge.
fn session_picker_header_runs(picker: &SessionPicker, width: u16) -> Vec<RowRun> {
    let width = usize::from(width.max(1));
    let right = clip_runs(session_picker_status_runs(picker), width);
    let right_width = runs_width(&right);
    let title = text::clip_text(
        session_picker_title(picker),
        width.saturating_sub(right_width + 1),
    );
    let spacing = width.saturating_sub(display_width(&title) + right_width);
    let mut title_run = row_run(Some("accent"), title);
    title_run.bold = true;
    let mut runs = vec![title_run];
    if spacing > 0 {
        runs.push(row_run(None, " ".repeat(spacing)));
    }
    runs.extend(right);
    runs
}

/// The key pair that walks the list: pi's hints print the two arrows as `↑↓`, and a keymap that
/// binds the walk to anything else keeps the display keys separated.
fn select_keys_display(keymap: &keymap::Keymap) -> String {
    let up = primary_display_keys(keymap, keymap::SELECT_UP);
    let down = primary_display_keys(keymap, keymap::SELECT_DOWN);
    match (arrow_glyph(&up), arrow_glyph(&down)) {
        (Some(up), Some(down)) => format!("{up}{down}"),
        _ => format!("{up}/{down}"),
    }
}

/// The glyph pi's hints print for an arrow key.
fn arrow_glyph(key: &str) -> Option<&'static str> {
    match key {
        "Up" => Some("↑"),
        "Down" => Some("↓"),
        _ => None,
    }
}

/// The session picker's two hint rows, in pi's split: walking and filtering on the first, the
/// actions on the second. A delete confirmation replaces them with the answers it takes.
fn session_picker_hint_runs(app: &App, picker: &SessionPicker, width: u16) -> [Vec<RowRun>; 2] {
    let width = usize::from(width.max(1));
    let keymap = app.keymap.current();
    let keys = |action: &str| primary_display_keys(&keymap, action);
    if picker.pending_delete.is_some() {
        let answers = hint_steps_text([
            (keys(keymap::SELECT_CONFIRM), "confirm"),
            (keys(keymap::SELECT_CANCEL), "cancel"),
        ]);
        return [
            clip_runs(
                [row_run(Some("error"), format!("Delete session? {answers}"))],
                width,
            ),
            Vec::new(),
        ];
    }
    let first = hint_steps_text([
        (select_keys_display(&keymap), "select"),
        (keys(keymap::INPUT_TAB), "scope"),
        (keys(keymap::SESSION_TOGGLE_NAMED_FILTER), "named"),
        (keys(keymap::SESSION_TOGGLE_PATH), "path"),
        (keys(keymap::SESSION_TOGGLE_SORT), "sort"),
        (keys(keymap::SESSION_DELETE), "delete"),
    ]);
    let second = hint_steps_text([
        (keys(keymap::SELECT_CONFIRM), "open"),
        (keys(keymap::SESSION_RENAME), "rename"),
        (keys(keymap::SELECT_CANCEL), "cancel"),
    ]);
    [
        clip_runs([row_run(Some("muted"), first)], width),
        clip_runs([row_run(Some("muted"), second)], width),
    ]
}

/// The message pi prints for an empty list, naming the key that widens the filter.
fn session_picker_empty_runs(app: &App, picker: &SessionPicker, width: u16) -> Vec<RowRun> {
    let keymap = app.keymap.current();
    let message = if picker.named_only {
        format!(
            "  No named sessions found. Press {} to show all.",
            primary_display_keys(&keymap, keymap::SESSION_TOGGLE_NAMED_FILTER)
        )
    } else if picker.scope == SessionScope::Current {
        format!(
            "  No sessions in current folder. Press {} to view all.",
            primary_display_keys(&keymap, keymap::INPUT_TAB)
        )
    } else {
        "  No sessions found".to_owned()
    };
    clip_runs([row_run(Some("muted"), message)], usize::from(width.max(1)))
}

/// The colour pi paints a session row's name: the delete confirmation first, then the session the
/// tab has open, then a name the user set.
fn session_picker_name_color(
    item: &SessionPickerItem,
    picker: &SessionPicker,
) -> Option<&'static str> {
    if picker.pending_delete == Some(item.id) {
        Some("error")
    } else if picker.current_session == Some(item.id) {
        Some("accent")
    } else if item.is_named() {
        Some("warning")
    } else {
        None
    }
}

/// One session path with the home directory shortened to `~`, like pi's `shortenHomePath`.
fn shorten_session_path(path: &Path, home: Option<&Path>) -> String {
    let path = path.to_string_lossy();
    sanitize_single_line(&crate::shorten_display_path(&path, None, home))
}

/// The prefix pi prints in front of the entry count: the session file while Ctrl+P shows paths,
/// and the working directory while the scope lists every folder.
fn session_picker_item_prefix(item: &SessionPickerItem, picker: &SessionPicker) -> String {
    let home = crate::home_dir();
    let mut prefix = String::new();
    if picker.show_path
        && let Some(path) = item.path.as_deref()
    {
        prefix.push_str(&shorten_session_path(path, home.as_deref()));
        prefix.push(' ');
    }
    if picker.scope == SessionScope::All
        && let Some(cwd) = item.cwd.as_deref()
    {
        prefix.push_str(&shorten_session_path(cwd, home.as_deref()));
        prefix.push(' ');
    }
    prefix
}

/// One session row: pi's `› ` cursor, the name in its state colour, and the entry count with the
/// age pushed to the right edge.
fn session_picker_row_runs(
    picker: &SessionPicker,
    item: &SessionPickerItem,
    selected: bool,
    now_ms: u64,
    width: u16,
) -> Vec<RowRun> {
    let width = usize::from(width.max(1));
    let right = format!(
        "{}{}",
        session_picker_item_prefix(item, picker),
        session_picker_item_stats(item, now_ms)
    );
    let right_width = display_width(&right);
    let name = text::clip_text(
        &session_picker_item_label(item),
        width.saturating_sub(2 + right_width + 2).max(10),
    );
    let spacing = width
        .saturating_sub(2 + display_width(&name) + right_width)
        .max(1);
    let mut name_run = row_run(session_picker_name_color(item, picker), name);
    name_run.bold = selected;
    let cursor = if selected { "› " } else { "  " };
    let right_color = if picker.pending_delete == Some(item.id) {
        "error"
    } else {
        "dim"
    };
    let mut runs = clip_runs(
        [
            row_run(selected.then_some("accent"), cursor),
            name_run,
            row_run(None, " ".repeat(spacing)),
            row_run(Some(right_color), right),
        ],
        width,
    );
    if selected {
        band_runs(&mut runs);
    }
    runs
}

/// The counter row pi prints under a list longer than the visible rows.
fn session_picker_counter_runs(selected: usize, count: usize) -> Vec<RowRun> {
    vec![row_run(
        Some("muted"),
        format!("  ({}/{count})", selected + 1),
    )]
}

#[cfg(test)]
fn session_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(session_picker_block(app, width).rows)
}

fn session_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.session_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([runs_row(session_picker_header_runs(picker, width))]);
    rows.extend(
        session_picker_hint_runs(app, picker, width)
            .into_iter()
            .map(runs_row),
    );
    rows.push(runs_row(query_row_runs(&picker.query, width, true)));
    if let Some(rename) = &picker.rename {
        let cursor = rename.cursor.min(rename.name.graphemes(true).count());
        let (before, after) = rename
            .name
            .grapheme_indices(true)
            .nth(cursor)
            .map_or((rename.name.as_str(), ""), |(byte, _)| {
                (&rename.name[..byte], &rename.name[byte..])
            });
        rows.push(muted_row(
            "  Rename session · Enter save · Esc cancel · Ctrl+U clear",
        ));
        rows.push(text::line(vec![
            text::plain("  "),
            text::plain(sanitize_single_line(before)),
            text::span(theme::fg("accent"), "▏"),
            text::plain(sanitize_single_line(after)),
        ]));
    }
    let filtered = &picker.filtered;
    if filtered.is_empty() {
        rows.push(runs_row(session_picker_empty_runs(app, picker, width)));
    }
    let now_ms = unix_now_ms();
    const VISIBLE_PICKER_ITEMS: usize = 10;
    let start = picker
        .selected
        .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
        .min(filtered.len().saturating_sub(VISIBLE_PICKER_ITEMS));
    for (index, item_index) in filtered
        .iter()
        .enumerate()
        .skip(start)
        .take(VISIBLE_PICKER_ITEMS)
    {
        rows.push_item(
            [runs_row(session_picker_row_runs(
                picker,
                &picker.items[*item_index],
                index == picker.selected,
                now_ms,
                width,
            ))],
            index,
        );
    }
    if filtered.len() > VISIBLE_PICKER_ITEMS {
        rows.push(runs_row(session_picker_counter_runs(
            picker.selected,
            filtered.len(),
        )));
    }
    rows
}

/// The tree help items in pi's `{keys} {label}` shape: every key comes from the current keymap,
/// and a step without a key keeps its word alone.
fn tree_help_items(app: &App) -> Vec<String> {
    let keymap = app.keymap.current();
    let step = |actions: &[&str], label: &'static str| {
        let keys = actions
            .iter()
            .map(|action| primary_display_keys(&keymap, action))
            .collect::<Vec<_>>()
            .join("/");
        if keys.is_empty() {
            label.to_owned()
        } else {
            format!("{keys} {label}")
        }
    };
    vec![
        "type to search".to_owned(),
        step(&[keymap::SELECT_UP, keymap::SELECT_DOWN], "move"),
        step(&[keymap::SELECT_PAGE_UP, keymap::SELECT_PAGE_DOWN], "page"),
        step(
            &[keymap::TREE_FOLD_OR_UP, keymap::TREE_UNFOLD_OR_DOWN],
            "fold",
        ),
        step(&[keymap::TREE_EDIT_LABEL], "label"),
        step(&[keymap::TREE_TOGGLE_LABEL_TIMESTAMP], "label times"),
        step(&[keymap::TREE_FILTER_CYCLE_FORWARD], "filter"),
        step(&[keymap::SELECT_CONFIRM], "open"),
        step(&[keymap::SELECT_CANCEL], "cancel"),
    ]
}

/// pi's help row under the tree title: the items ` · `-joined and wrapped at `width`, every line
/// muted and indented two columns.
fn tree_help_runs(app: &App, width: u16) -> Vec<Vec<RowRun>> {
    let width = usize::from(width.max(1));
    let mut lines: Vec<String> = Vec::new();
    let mut current = String::new();
    for item in tree_help_items(app) {
        if current.is_empty() {
            current = format!("  {item}");
        } else if display_width(&current) + 3 + display_width(&item) <= width {
            current.push_str(" · ");
            current.push_str(&item);
        } else {
            lines.push(current);
            current = format!("  {item}");
        }
    }
    if !current.is_empty() {
        lines.push(current);
    }
    lines
        .into_iter()
        .map(|line| vec![row_run(Some("muted"), text::clip_text(&line, width))])
        .collect()
}

/// The title pi prints over the tree, indented two columns and bold in the accent colour.
fn tree_title_runs() -> Vec<RowRun> {
    let mut title = row_run(Some("accent"), "  Session Tree");
    title.bold = true;
    vec![title]
}

/// The tree's query line: the shared editable row, with the cursor reversed only while the tree
/// owns the keys instead of the label editor.
fn tree_search_row(picker: &BranchPicker, focused: bool, width: u16) -> Option<Line<'static>> {
    picker
        .tree
        .as_ref()
        .map(|tree| runs_row(query_row_runs(&tree.search_query, width, focused)))
}

/// The columns kept in front of the tree body while the row pans: the `› ` cursor.
const TREE_GUTTER_WIDTH: usize = 2;
/// The fewest columns of the selected entry text the viewport keeps after its anchor.
const MIN_VISIBLE_ANCHOR_CONTENT_WIDTH: usize = 4;
/// The most columns of the selected entry text the viewport keeps after its anchor.
const MAX_VISIBLE_ANCHOR_CONTENT_WIDTH: usize = 20;
/// The fewest columns of context the viewport keeps before the selected anchor.
const MIN_ANCHOR_CONTEXT_WIDTH: usize = 2;
/// The most columns of context the viewport keeps before the selected anchor.
const MAX_ANCHOR_CONTEXT_WIDTH: usize = 12;

/// One tree row in the horizontal viewport: the fixed cursor gutter and the body that pans left
/// with the selected row.
struct TreeViewportRow {
    gutter: Vec<RowRun>,
    body: Vec<RowRun>,
    /// The column where the entry text starts, after the indentation and markers.
    anchor: usize,
    body_width: usize,
    selected: bool,
}

/// One tree row from the parts pi paints: the indent is dim, the fold and path markers are
/// accent, the label is warning, the timestamp is muted, and the entry text takes the colour of
/// its kind. The selected row takes pi's `selectedBg` band and bold entry text.
fn tree_viewport_row(tree: &crate::TreeRow, selected: bool) -> TreeViewportRow {
    let mut body = vec![row_run(Some("dim"), tree.prefix.clone())];
    if !tree.fold_marker.is_empty() {
        body.push(row_run(Some("accent"), tree.fold_marker));
    }
    if tree.on_active_path {
        body.push(row_run(Some("accent"), "• "));
    }
    let anchor = runs_width(&body);
    if let Some(label) = &tree.label {
        body.push(row_run(Some("warning"), format!("[{label}] ")));
    }
    if let Some(timestamp) = &tree.label_timestamp {
        body.push(row_run(Some("muted"), format!("{timestamp} ")));
    }
    body.extend(tree.content.iter().map(|run| RowRun {
        text: run.text.clone(),
        foreground: run.foreground,
        background: None,
        bold: selected,
        reversed: false,
    }));
    let body_width = runs_width(&body);
    let mut gutter = if selected {
        vec![row_run(Some("accent"), "› ")]
    } else {
        vec![row_run(None, "  ")]
    };
    if selected {
        band_runs(&mut gutter);
        band_runs(&mut body);
    }
    TreeViewportRow {
        gutter,
        body,
        anchor,
        body_width,
        selected,
    }
}

/// `runs` with the columns before `start` dropped and at most `width` columns kept, each run
/// keeping its style.
fn slice_runs(runs: &[RowRun], start: usize, width: usize) -> Vec<RowRun> {
    let mut sliced = Vec::new();
    let mut column = 0;
    let mut remaining = width;
    for run in runs {
        if remaining == 0 {
            break;
        }
        let mut text = String::new();
        for grapheme in run.text.graphemes(true) {
            let grapheme_width = crate::grapheme_width(grapheme);
            if column < start {
                column += grapheme_width;
                continue;
            }
            if grapheme_width > remaining {
                remaining = 0;
                break;
            }
            text.push_str(grapheme);
            remaining -= grapheme_width;
        }
        if !text.is_empty() {
            let mut sliced_run = run.clone();
            sliced_run.text = text;
            sliced.push(sliced_run);
        }
    }
    sliced
}

/// The visible tree rows in pi's horizontal viewport: the cursor gutter stays in place and the
/// bodies shift left only when the selected row's entry text would otherwise be cut off.
fn tree_viewport_runs(rows: &[TreeViewportRow], width: u16) -> Vec<Vec<RowRun>> {
    let width = usize::from(width.max(1));
    let viewport_width = width.saturating_sub(TREE_GUTTER_WIDTH);
    let max_body_width = rows
        .iter()
        .map(|row| row.body_width)
        .max()
        .unwrap_or_default();
    let max_scroll = max_body_width.saturating_sub(viewport_width);
    let scroll = if max_scroll == 0 {
        0
    } else {
        rows.iter().find(|row| row.selected).map_or(0, |row| {
            let min_visible = MAX_VISIBLE_ANCHOR_CONTENT_WIDTH
                .min(MIN_VISIBLE_ANCHOR_CONTENT_WIDTH.max(viewport_width / 3));
            if row.anchor <= viewport_width.saturating_sub(min_visible) {
                return 0;
            }
            let context =
                MAX_ANCHOR_CONTEXT_WIDTH.min(MIN_ANCHOR_CONTEXT_WIDTH.max(viewport_width / 4));
            max_scroll.min(row.anchor.saturating_sub(context))
        })
    };
    rows.iter()
        .map(|row| {
            let mut runs = row.gutter.clone();
            if scroll > 0 {
                runs.extend(slice_runs(&row.body, scroll, viewport_width));
            } else {
                runs.extend(row.body.iter().cloned());
            }
            clip_runs(runs, width)
        })
        .collect()
}

/// The filter labels pi appends to the entry count.
fn tree_status_labels(picker: &BranchPicker) -> String {
    let Some(tree) = &picker.tree else {
        return String::new();
    };
    let mut labels = tree.filter.status_label().to_owned();
    if tree.show_label_timestamps {
        labels.push_str(" [+label time]");
    }
    labels
}

#[cfg(test)]
fn branch_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(branch_picker_block(app, width).rows)
}

fn branch_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.branch_picker else {
        return PickerBlock::default();
    };
    if matches!(picker.kind, BranchPickerKind::Fork) {
        return fork_picker_block(app, picker, width);
    }
    tree_picker_block(app, picker, width)
}

/// The trust picker title, bold in the accent colour like pi's `Project trust`.
fn trust_title_runs() -> Vec<RowRun> {
    let mut title = row_run(Some("accent"), "Project trust");
    title.bold = true;
    vec![title]
}

/// The saved project decision in words; `partial` is the Vanora-only state a
/// project plugin hash set falls into when only some hashes match settings.
fn trust_saved_decision_label(picker: &crate::TrustPicker) -> &'static str {
    match picker.saved_decision() {
        crate::TrustSavedDecision::Trusted => "trusted",
        crate::TrustSavedDecision::Untrusted => "untrusted",
        crate::TrustSavedDecision::Partial => "partial",
    }
}

/// One trust option row: the cursor, pi's saved-option check mark, and the label.
fn trust_option_runs(label: &str, selected: bool, saved: bool, width: u16) -> Vec<RowRun> {
    let cursor = if selected {
        row_run(Some("accent"), "→ ")
    } else {
        row_run(None, "  ")
    };
    let marker = saved.then(|| row_run(Some("accent"), "✓ "));
    let label = row_run(if selected { Some("accent") } else { None }, label);
    clip_runs(
        std::iter::once(cursor)
            .chain(marker)
            .chain(std::iter::once(label)),
        usize::from(width.max(1)),
    )
}

/// The trust picker footer: its keys come from the current keymap.
fn trust_hint_runs(app: &App, width: u16) -> Vec<RowRun> {
    let keymap = app.keymap.current();
    let content = format!(
        "  {} select · {} save · {} cancel",
        select_keys_display(&keymap),
        primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
        primary_display_keys(&keymap, keymap::SELECT_CANCEL),
    );
    clip_runs([row_run(Some("muted"), content)], usize::from(width.max(1)))
}

/// The project trust picker: pi's title and path over the saved decision, the
/// open session's trust state, the project plugin hashes, and the two options.
///
/// Vanora has no directory-level trust chain, so the list is the project's
/// plugin hashes and the saved decision is `trusted`, `untrusted`, or `partial`.
fn trust_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.trust_picker else {
        return PickerBlock::default();
    };
    let columns = usize::from(width.max(1));
    let workspace = sanitize_single_line(&picker.workspace.display().to_string());
    let session = if picker.session_trusted {
        "trusted"
    } else {
        "untrusted"
    };
    let mut rows = PickerBlock::new([
        runs_row(trust_title_runs()),
        muted_row(text::clip_text(&workspace, columns)),
        blank_row(),
        muted_row(text::clip_text(
            &format!(
                "Saved decision: {} ({workspace})",
                trust_saved_decision_label(picker)
            ),
            columns,
        )),
        muted_row(text::clip_text(
            &format!("Current session: {session}"),
            columns,
        )),
        dim_row("Changes apply to future sessions."),
        blank_row(),
    ]);
    for plugin in &picker.plugins {
        let mut runs = vec![row_run(Some("muted"), "  ")];
        if plugin.trusted {
            runs.push(row_run(Some("accent"), "✓ "));
        }
        runs.push(row_run(
            Some(if plugin.trusted { "text" } else { "muted" }),
            sanitize_single_line(&plugin.name),
        ));
        rows.push(runs_row(clip_runs(runs, columns)));
    }
    rows.push(blank_row());
    for (index, label) in TRUST_PICKER_OPTIONS.iter().enumerate() {
        rows.push_item(
            [runs_row(trust_option_runs(
                label,
                index == picker.selected,
                picker.option_is_saved(index),
                width,
            ))],
            index,
        );
    }
    rows.push(blank_row());
    rows.push(runs_row(trust_hint_runs(app, width)));
    rows
}

#[cfg(test)]
fn trust_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(trust_picker_block(app, width).rows)
}

/// pi's title over the fork list, bold in the accent colour.
fn fork_title_runs() -> Vec<RowRun> {
    let mut title = row_run(Some("accent"), "Fork from Message");
    title.bold = true;
    vec![title]
}

/// pi's one-line explanation under the fork title.
const FORK_DESCRIPTION: &str =
    "Select a user message to copy the active path up to that point into a new session";

/// The fork list's footer, with every key taken from the current keymap.
fn fork_hint_content(app: &App) -> String {
    let keymap = app.keymap.current();
    format!(
        "  {} select · {} open · {} cancel",
        select_keys_display(&keymap),
        primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
        primary_display_keys(&keymap, keymap::SELECT_CANCEL),
    )
}

/// One message row of the fork list: the cursor and the message, clipped to `width` and bold
/// while selected.
fn fork_message_runs(message: &str, selected: bool, width: u16) -> Vec<RowRun> {
    let cursor = if selected {
        row_run(Some("accent"), "› ")
    } else {
        row_run(None, "  ")
    };
    let mut message_run = row_run(
        None,
        text::clip_text(message, usize::from(width.max(1)).saturating_sub(2)),
    );
    message_run.bold = selected;
    vec![cursor, message_run]
}

/// The fork list: pi's title and explanation over two-line message entries, the window counter,
/// and the selection keys.
fn fork_picker_block(app: &App, picker: &BranchPicker, width: u16) -> PickerBlock {
    let width = width.max(1);
    let mut rows = PickerBlock::new([
        runs_row(fork_title_runs()),
        muted_row(text::clip_text(FORK_DESCRIPTION, usize::from(width))),
    ]);
    if picker.items.is_empty() {
        rows.push(muted_row("  No user messages found"));
        rows.push(muted_row(text::clip_text(
            &fork_hint_content(app),
            usize::from(width),
        )));
        return rows;
    }
    const VISIBLE_PICKER_ITEMS: usize = 10;
    let start = picker
        .selected
        .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
        .min(picker.items.len().saturating_sub(VISIBLE_PICKER_ITEMS));
    let end = (start + VISIBLE_PICKER_ITEMS).min(picker.items.len());
    for (index, item) in picker
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(VISIBLE_PICKER_ITEMS)
    {
        let message = match &item.row {
            BranchPickerRow::Fork(message) => message.as_str(),
            BranchPickerRow::Tree(_) => "",
        };
        // The message, its counter and the gap under it are one selectable entry.
        rows.push_item(
            [
                runs_row(fork_message_runs(message, index == picker.selected, width)),
                muted_row(format!("  Message {} of {}", index + 1, picker.items.len())),
                blank_row(),
            ],
            index,
        );
    }
    if start > 0 || end < picker.items.len() {
        rows.push(muted_row(format!(
            "  ({}/{})",
            picker.selected + 1,
            picker.items.len()
        )));
    }
    rows.push(muted_row(text::clip_text(
        &fork_hint_content(app),
        usize::from(width),
    )));
    rows
}

/// The `/tree` picker: pi's title, wrapped help, and search line over the indented rows and the
/// entry count.
fn tree_picker_block(app: &App, picker: &BranchPicker, width: u16) -> PickerBlock {
    let mut rows = PickerBlock::new([runs_row(tree_title_runs())]);
    rows.extend(tree_help_runs(app, width).into_iter().map(runs_row));
    if let Some(row) = tree_search_row(picker, app.tree_label_edit.is_none(), width) {
        rows.push(row);
    }
    if let Some(editor) = &app.tree_label_edit {
        let cursor = editor.cursor.min(editor.text.graphemes(true).count());
        let (before, after) = editor
            .text
            .grapheme_indices(true)
            .nth(cursor)
            .map_or((editor.text.as_str(), ""), |(byte, _)| {
                (&editor.text[..byte], &editor.text[byte..])
            });
        rows.push(muted_row(
            "  Edit label · Enter save · empty clears · Esc cancel",
        ));
        rows.push(text::line(vec![
            text::plain("  ["),
            text::plain(sanitize_single_line(before)),
            text::span(theme::fg("accent"), "▏"),
            text::plain(sanitize_single_line(after)),
            text::plain("]"),
        ]));
    }
    if picker.items.is_empty() {
        rows.push(muted_row("  No entries found"));
        rows.push(muted_row(format!("  (0/0){}", tree_status_labels(picker))));
        return rows;
    }
    const VISIBLE_PICKER_ITEMS: usize = 10;
    let start = picker
        .selected
        .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
        .min(picker.items.len().saturating_sub(VISIBLE_PICKER_ITEMS));
    let mut window = Vec::new();
    let mut window_items = Vec::new();
    for (index, item) in picker
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(VISIBLE_PICKER_ITEMS)
    {
        if let BranchPickerRow::Tree(tree) = &item.row {
            window_items.push(index);
            window.push(tree_viewport_row(tree, index == picker.selected));
        }
    }
    for (item, runs) in window_items.iter().zip(tree_viewport_runs(&window, width)) {
        rows.push_item([runs_row(runs)], *item);
    }
    rows.push(muted_row(format!(
        "  ({}/{}){}",
        picker.selected + 1,
        picker.items.len(),
        tree_status_labels(picker)
    )));
    rows
}

/// The widest label column the settings list leaves before the value column.
///
/// pi caps the column so a long label cannot push the value off a narrow row.
const SETTINGS_LABEL_MAX_WIDTH: usize = 36;
/// The space between the settings label column and the value column.
const SETTINGS_VALUE_SEPARATOR: &str = "  ";

/// The label column of a settings list: the widest label, capped at
/// [`SETTINGS_LABEL_MAX_WIDTH`].
fn settings_label_width<'a>(labels: impl Iterator<Item = &'a str>) -> usize {
    labels
        .map(display_width)
        .max()
        .unwrap_or_default()
        .min(SETTINGS_LABEL_MAX_WIDTH)
}

/// One settings row: the select cursor, the label padded to `label_width`, and the value.
///
/// The settings list aligns every value after its widest label, so it does not use the select
/// list's fixed description column. The finished row is clipped to `width`, so a row always
/// paints one terminal row.
fn settings_row_content(
    label: &str,
    value: &str,
    label_width: usize,
    selected: bool,
    width: u16,
) -> String {
    let prefix = if selected { SELECT_CURSOR } else { "  " };
    let label = text::clip_text(label, label_width);
    let content = format!(
        "{prefix}{label}{}{SETTINGS_VALUE_SEPARATOR}{value}",
        " ".repeat(label_width.saturating_sub(display_width(&label)))
    );
    text::clip_text(&content, usize::from(width.max(1)))
}

/// One settings row, the selected row in the accent color and every other row in the muted one.
fn settings_row(
    label: &str,
    value: &str,
    label_width: usize,
    selected: bool,
    width: u16,
) -> Line<'static> {
    let content = settings_row_content(label, value, label_width, selected, width);
    let style = if selected {
        theme::fg("accent")
    } else {
        theme::fg("muted")
    };
    text::line(vec![text::span(style, content)])
}

/// The selected setting's description, wrapped to the `width - 4` pi wraps it to and carrying
/// the two spaces it indents every row with.
fn settings_description_lines(description: &str, width: u16) -> Vec<String> {
    let wrap_width = usize::from(width.max(1)).saturating_sub(4).max(1);
    let line = text::line(vec![text::plain(description.to_owned())]);
    text::wrap_lines(&[line], wrap_width)
        .into_iter()
        .map(|line| {
            let wrapped = line
                .spans
                .into_iter()
                .map(|span| span.content.into_owned())
                .collect::<String>();
            format!("  {wrapped}")
        })
        .collect()
}

/// The settings footer: pi names `Space` beside the confirm key because the settings list changes
/// a value on either of them.
fn settings_hint_content(app: &App) -> String {
    let keymap = app.keymap.current();
    format!(
        "  {}/Space to change · {} to cancel",
        primary_display_keys(&keymap, keymap::SELECT_CONFIRM),
        primary_display_keys(&keymap, keymap::SELECT_CANCEL),
    )
}

#[cfg(test)]
fn settings_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(settings_picker_block(app, width).rows)
}

fn settings_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.settings_picker else {
        return PickerBlock::default();
    };
    // The settings list never shows together with the pickers it opens.
    if app.model_picker.is_some() || app.theme_picker.is_some() || app.thinking_picker.is_some() {
        return PickerBlock::default();
    }
    let mut rows = PickerBlock::new([header_row("── Settings ──")]);
    let label_width = settings_label_width(picker.items.iter().map(|row| row.label()));
    const VISIBLE_PICKER_ITEMS: usize = 10;
    let start = picker
        .selected
        .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
        .min(picker.items.len().saturating_sub(VISIBLE_PICKER_ITEMS));
    for (index, row) in picker
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(VISIBLE_PICKER_ITEMS)
    {
        rows.push_item(
            [settings_row(
                row.label(),
                &settings_row_value(app, *row),
                label_width,
                index == picker.selected,
                width,
            )],
            index,
        );
    }
    if picker.items.len() > VISIBLE_PICKER_ITEMS {
        rows.push(dim_row(format!(
            "  ({}/{})",
            picker.selected + 1,
            picker.items.len()
        )));
    }
    if let Some(row) = picker.items.get(picker.selected) {
        rows.push(blank_row());
        rows.extend(
            settings_description_lines(row.description(), width)
                .into_iter()
                .map(dim_row),
        );
    }
    rows.push(blank_row());
    rows.push(dim_row(text::clip_text(
        &settings_hint_content(app),
        usize::from(width.max(1)),
    )));
    rows
}

/// pi's note above the model list when the session has no scoped model list, so the picker can
/// only offer the models the configured providers answered with.
const MODEL_PICKER_NO_SCOPE_WARNING: &str =
    "Only showing models from configured providers. Use /login to add providers.";

/// The scope toggle row, shown only when the session has a scoped model list.
fn model_picker_scope_row(scope: ModelScope) -> Line<'static> {
    let active = theme::fg("accent");
    let inactive = theme::fg("muted");
    text::line(vec![
        text::span(theme::fg("muted"), "Scope: "),
        text::span(
            if scope == ModelScope::All {
                active
            } else {
                inactive
            },
            ModelScope::All.label(),
        ),
        text::span(theme::fg("muted"), " | "),
        text::span(
            if scope == ModelScope::Scoped {
                active
            } else {
                inactive
            },
            ModelScope::Scoped.label(),
        ),
    ])
}

/// One model row in pi's `{✓| } {model_id} ({name}) [{provider}]` format.
fn model_picker_row_content(
    app: &App,
    item: &crate::PromptAutocompleteItem,
    selected: bool,
    width: u16,
) -> String {
    let (provider, model_id) = model_picker_identity(&item.value);
    let cursor = if selected { "→ " } else { "  " };
    let current = if app.current_model_value.as_deref() == Some(item.value.as_str()) {
        "✓"
    } else {
        " "
    };
    let mut content = format!("{cursor}{current} {model_id}");
    let name = sanitize_single_line(&item.description);
    if let Some(name) = distinct_model_name(&item.value, &name) {
        content.push_str(&format!(" ({name})"));
    }
    if !provider.is_empty() {
        content.push_str(&format!(" [{provider}]"));
    }
    if app.default_model_value.as_deref() == Some(item.value.as_str()) {
        content.push_str(" · default");
    }
    text::clip_text(&content, usize::from(width.max(1)))
}

fn model_picker_row(
    app: &App,
    item: &crate::PromptAutocompleteItem,
    selected: bool,
    width: u16,
) -> Line<'static> {
    let content = model_picker_row_content(app, item, selected, width);
    let style = if selected {
        theme::style(Some("text"), Some("selectedBg"))
    } else {
        theme::fg("muted")
    };
    let line = text::line(vec![text::span(style, content)]);
    if selected {
        text::pad(line, width.max(1))
    } else {
        line
    }
}

/// The model picker footer: filter the list, switch scope when the session has one, switch the
/// model, or save it as the default.
fn model_picker_hints(app: &App) -> Vec<PickerHint> {
    let mut hints = vec![
        (&[][..], "type filter"),
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
    ];
    if !app.scoped_models.is_empty() {
        hints.push((&[keymap::INPUT_TAB], "scope"));
    }
    hints.push((&[keymap::SELECT_CONFIRM], "switch"));
    hints.push((&[keymap::MODELS_SAVE], "default"));
    hints.push((&[keymap::SELECT_CANCEL], "cancel"));
    hints
}

#[cfg(test)]
fn model_picker(app: &App, width: u16) -> Vec<Line<'static>> {
    block(model_picker_block(app, width).rows)
}

fn model_picker_block(app: &App, width: u16) -> PickerBlock {
    let Some(picker) = &app.model_picker else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([header_row("── Select model ──")]);
    if app.scoped_models.is_empty() {
        rows.push(warning_row(MODEL_PICKER_NO_SCOPE_WARNING));
    } else {
        rows.push(model_picker_scope_row(app.model_picker_scope));
    }
    rows.push(runs_row(query_row_runs(&picker.query, width, true)));
    let filtered = &picker.filtered;
    if filtered.is_empty() {
        rows.push(muted_row("  No matching models"));
    } else {
        const VISIBLE_PICKER_ITEMS: usize = 10;
        let start = picker
            .selected
            .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
            .min(filtered.len().saturating_sub(VISIBLE_PICKER_ITEMS));
        for (index, item_index) in filtered
            .iter()
            .enumerate()
            .skip(start)
            .take(VISIBLE_PICKER_ITEMS)
        {
            rows.push_item(
                [model_picker_row(
                    app,
                    &picker.items[*item_index],
                    index == picker.selected,
                    width,
                )],
                index,
            );
        }
        if filtered.len() > VISIBLE_PICKER_ITEMS {
            rows.push(muted_row(format!(
                "  ({}/{})",
                picker.selected + 1,
                filtered.len()
            )));
        }
        rows.push(muted_row(format!(
            "  Model Name: {}",
            model_picker_display_name(
                picker
                    .filtered_item(picker.selected)
                    .expect("the selected model row is in the filtered list")
            )
        )));
    }
    match model_picker_refresh_status(app) {
        Some(ModelPickerRefreshStatus::Refreshing) => {
            rows.push(muted_row("  Refreshing model catalogs…"));
        }
        Some(ModelPickerRefreshStatus::Failed(status)) => {
            rows.push(error_row(sanitize_single_line(status)));
        }
        None => {}
    }
    rows.push(hint_row(app, width, &model_picker_hints(app)));
    rows
}

/// The name the model picker's tail row shows: the catalog name, or the model id when the catalog
/// has none.
fn model_picker_display_name(item: &crate::PromptAutocompleteItem) -> String {
    let name = sanitize_single_line(&item.description);
    if name.is_empty() {
        model_picker_identity(&item.value).1.to_owned()
    } else {
        name
    }
}

/// The refresh state the model picker paints below the list: the catalog refresh still in flight,
/// or the failure the last one left in the status line.
enum ModelPickerRefreshStatus<'a> {
    Refreshing,
    Failed(&'a str),
}

fn model_picker_refresh_status(app: &App) -> Option<ModelPickerRefreshStatus<'_>> {
    if app.model_catalog_refresh.is_some() {
        return Some(ModelPickerRefreshStatus::Refreshing);
    }
    app.status
        .starts_with(MODEL_CATALOG_REFRESH_FAILED)
        .then_some(ModelPickerRefreshStatus::Failed(app.status.as_str()))
}

/// The scoped-models editor's subtitle: what the list edits, without repeating the footer keys.
fn scoped_models_subtitle(app: &App) -> String {
    format!(
        "  Session-only. {} to save to settings.",
        app.keymap.current().display_keys(keymap::MODELS_SAVE)
    )
}

/// The scoped-models editor footer: toggle rows, bulk-select, reorder, and save.
fn scoped_models_hints() -> Vec<PickerHint> {
    vec![
        (&[keymap::SELECT_UP, keymap::SELECT_DOWN], "select"),
        (&[keymap::SELECT_CONFIRM], "toggle"),
        (&[keymap::MODELS_ENABLE_ALL], "all"),
        (&[keymap::MODELS_CLEAR_ALL], "clear"),
        (&[keymap::MODELS_TOGGLE_PROVIDER], "provider"),
        (
            &[keymap::MODELS_REORDER_UP, keymap::MODELS_REORDER_DOWN],
            "reorder",
        ),
        (&[keymap::MODELS_SAVE], "save"),
        (&[keymap::SELECT_CANCEL], "close"),
    ]
}

#[cfg(test)]
fn scoped_models_editor(app: &App, width: u16) -> Vec<Line<'static>> {
    block(scoped_models_editor_block(app, width).rows)
}

fn scoped_models_editor_block(app: &App, width: u16) -> PickerBlock {
    let Some(editor) = &app.scoped_models_editor else {
        return PickerBlock::default();
    };
    let mut rows = PickerBlock::new([
        header_row("── Model scope ──"),
        muted_row(scoped_models_subtitle(app)),
    ]);
    const VISIBLE_MODELS: usize = 10;
    let start = editor
        .selected
        .saturating_sub(VISIBLE_MODELS / 2)
        .min(editor.items.len().saturating_sub(VISIBLE_MODELS));
    for (index, item) in editor
        .items
        .iter()
        .enumerate()
        .skip(start)
        .take(VISIBLE_MODELS)
    {
        let checked = if scoped_selection_is_enabled(editor.enabled_ids.as_deref(), &item.key) {
            "✓"
        } else {
            " "
        };
        let label = format!("{checked} {}", item.model_id);
        let mut parts = Vec::new();
        if !item.name.is_empty() && item.name != item.model_id {
            parts.push(sanitize_single_line(&item.name));
        }
        parts.push(format!("[{}]", item.provider));
        if item.current {
            parts.push("current".to_owned());
        }
        let description = parts.join(" · ");
        rows.push_item(
            [select_row(
                &label,
                &description,
                index == editor.selected,
                width,
            )],
            index,
        );
    }
    if editor.items.len() > VISIBLE_MODELS {
        rows.push(muted_row(format!(
            "  ({}/{})",
            editor.selected + 1,
            editor.items.len()
        )));
    }
    rows.push(muted_row(format!(
        "  {}",
        scoped_selection_label(editor.enabled_ids.as_deref(), editor.items.len())
    )));
    rows.push(hint_row(app, width, &scoped_models_hints()));
    rows
}

fn login_panel(app: &App) -> Vec<Line<'static>> {
    login::render_panel(app).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::path::PathBuf;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::text::Line;

    use super::*;
    use crate::widgets::{equivalence, init_test_theme, text};
    use crate::{
        BranchPicker, BranchPickerItem, BranchPickerKind, BranchPoint, EntryId, InteractionKind,
        ModelCatalogRefreshRequest, ModelScope, PromptAutocompleteItem, RunState, ScopedModel,
        ScopedModelsEditor, ScopedModelsEditorItem, SessionId, SessionPicker, SessionPickerItem,
        SessionRenameEditor, SessionScope, SessionSort, SessionTreeFilter, SessionTreeState,
        SettingsPicker, SettingsRow, StreamingToolCall, ThemePicker, ThinkingLevel, ThinkingPicker,
        TreeLabelEditor, TreeRow, TreeTextRun, TrustPicker, UiInteractionRequest,
        filtered_model_picker_items, filtered_session_picker_items, overlay_lines,
        scoped_model_key, wrap_text,
    };

    /// The bodies the overlay is appended to: one ends on a row boundary, the other ends with a
    /// partial line that the overlay's separator newline terminates.
    const BODIES: [&str; 2] = ["alpha\nbeta\n", "alpha\nbeta\npartial"];

    /// The list positions every picker case covers.
    const SELECTIONS: [(&str, usize); 3] = [("first", 0), ("middle", 1), ("last", 2)];

    const WIDTHS: [usize; 3] = [40, 80, 120];

    fn frame_width(width: usize) -> u16 {
        u16::try_from(width).expect("test widths fit a frame width")
    }

    fn test_app() -> App {
        init_test_theme();
        App::new("test-provider", None, "test-model", String::new(), None)
    }

    fn app_with(build: impl FnOnce(&mut App)) -> App {
        let mut app = test_app();
        build(&mut app);
        app
    }

    fn trust_picker_state(plugins: &[(&str, &str)], trusted: &[(&str, &str)]) -> TrustPicker {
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

    fn model_item(value: &str, description: &str) -> PromptAutocompleteItem {
        PromptAutocompleteItem {
            value: value.to_owned(),
            label: value.to_owned(),
            description: description.to_owned(),
            is_directory: false,
        }
    }

    fn thinking_picker() -> ThinkingPicker {
        ThinkingPicker {
            items: ["low", "medium", "high"]
                .into_iter()
                .map(|level| model_item(level, ""))
                .collect(),
            selected: 0,
        }
    }

    fn session_items(count: usize) -> Vec<SessionPickerItem> {
        (0..count)
            .map(|index| SessionPickerItem {
                id: SessionId::new(),
                name: format!("session {index}"),
                display_name: None,
                entries: index + 3,
                cwd: None,
                last_message_at_ms: None,
                path: None,
            })
            .collect()
    }

    fn session_picker_state(
        items: Vec<SessionPickerItem>,
        selected: usize,
        rename: Option<SessionRenameEditor>,
    ) -> SessionPicker {
        let mut picker = SessionPicker::new(items, None, None);
        picker.selected = selected;
        picker.rename = rename;
        picker
    }

    /// One tree row for the overlay fixtures: the given indentation and the entry text painted
    /// in `foreground`.
    fn tree_item(prefix: &str, text: &str, foreground: Option<&'static str>) -> BranchPickerItem {
        BranchPickerItem {
            point: BranchPoint::Current,
            prompt: None,
            entry_id: Some(EntryId::new()),
            row: BranchPickerRow::Tree(TreeRow {
                prefix: prefix.to_owned(),
                fold_marker: "",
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

    fn tree_items(count: usize) -> Vec<BranchPickerItem> {
        (0..count)
            .map(|index| tree_item("", &format!("turn {index}"), None))
            .collect()
    }

    fn fork_items(count: usize) -> Vec<BranchPickerItem> {
        (0..count)
            .map(|index| BranchPickerItem {
                point: BranchPoint::Current,
                prompt: None,
                entry_id: Some(EntryId::new()),
                row: BranchPickerRow::Fork(format!("turn {index}")),
            })
            .collect()
    }

    fn session_tree(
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

    fn scoped_items(count: usize) -> Vec<ScopedModelsEditorItem> {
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

    fn model_items(count: usize) -> Vec<PromptAutocompleteItem> {
        (0..count)
            .map(|index| {
                model_item(
                    &format!("test-provider/model-{index}"),
                    &format!("Model {index}"),
                )
            })
            .collect()
    }

    fn scoped_models(values: &[&str]) -> Vec<ScopedModel> {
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

    fn streaming_call(id: &str, name: &str, arguments: &str) -> StreamingToolCall {
        StreamingToolCall {
            id: id.to_owned(),
            name: name.to_owned(),
            arguments: arguments.to_owned(),
        }
    }

    /// Every overlay state the oracle covers, one app per state.
    fn overlay_cases() -> Vec<(String, App)> {
        let mut cases: Vec<(String, App)> = Vec::new();
        let mut push = |label: String, app: App| cases.push((label, app));

        let streamed = |expanded: bool| {
            app_with(|app| {
                app.show_streaming_tool_details = expanded;
                app.streaming_tool_calls.insert(
                    0,
                    streaming_call("call-1", "write_file", "{\n  \"path\": \"src/main.rs\"\n}"),
                );
                app.streaming_tool_calls.insert(
                    1,
                    streaming_call(
                        "call-2",
                        "bash",
                        "{\n  \"command\": \"cargo test --locked\"\n}",
                    ),
                );
            })
        };
        push("streamed tool call collapsed".to_owned(), streamed(false));
        push("streamed tool call expanded".to_owned(), streamed(true));

        for (label, selected) in SELECTIONS {
            push(
                format!("thinking picker selected {label}"),
                app_with(|app| {
                    app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::Medium);
                    app.thinking_picker = Some(ThinkingPicker {
                        selected,
                        ..thinking_picker()
                    });
                }),
            );
        }
        push(
            "thinking picker with no items".to_owned(),
            app_with(|app| {
                app.thinking_picker = Some(ThinkingPicker {
                    items: Vec::new(),
                    selected: 0,
                })
            }),
        );

        for (label, selected) in SELECTIONS {
            push(
                format!("theme picker selected {label}"),
                app_with(|app| {
                    app.theme_picker = Some(ThemePicker {
                        items: vec!["dark".to_owned(), "light".to_owned(), "custom".to_owned()],
                        selected,
                    });
                }),
            );
        }
        push(
            "theme picker with no items".to_owned(),
            app_with(|app| {
                app.theme_picker = Some(ThemePicker {
                    items: Vec::new(),
                    selected: 0,
                })
            }),
        );

        for (label, selected) in SELECTIONS {
            push(
                format!("session picker selected {label}"),
                app_with(|app| {
                    app.session_picker =
                        Some(session_picker_state(session_items(3), selected, None));
                }),
            );
        }
        push(
            "session picker scrolled".to_owned(),
            app_with(|app| {
                app.session_picker = Some(session_picker_state(session_items(11), 10, None));
            }),
        );
        push(
            "session picker with no items".to_owned(),
            app_with(|app| {
                app.session_picker = Some(session_picker_state(Vec::new(), 0, None));
            }),
        );
        push(
            "session picker filtered and scoped".to_owned(),
            app_with(|app| {
                let mut items = session_items(12);
                for (index, item) in items.iter_mut().enumerate() {
                    item.cwd = Some(PathBuf::from(if index == 0 {
                        "/work/other"
                    } else {
                        "/work/project"
                    }));
                }
                let mut picker = session_picker_state(items, 10, None);
                picker.query = LineEditor::at_end("session");
                picker.refilter();
                picker.scope = SessionScope::Current;
                picker.refilter();
                picker.current_dir = Some(PathBuf::from("/work/project"));
                picker.refilter();
                app.session_picker = Some(picker);
            }),
        );
        push(
            "session picker rename editor".to_owned(),
            app_with(|app| {
                app.session_picker = Some(session_picker_state(
                    session_items(3),
                    1,
                    Some(SessionRenameEditor {
                        session_id: SessionId::new(),
                        name: "release notes".to_owned(),
                        cursor: 7,
                    }),
                ));
            }),
        );
        push(
            "session picker with paths and folders".to_owned(),
            app_with(|app| {
                let mut items = session_items(3);
                for item in &mut items {
                    item.cwd = Some(PathBuf::from("/work/project"));
                    item.path = Some(PathBuf::from("/work/.vanora/sessions/session.jsonl"));
                }
                let mut picker = session_picker_state(items, 1, None);
                picker.show_path = true;
                app.session_picker = Some(picker);
            }),
        );
        push(
            "session picker with no named sessions".to_owned(),
            app_with(|app| {
                let mut picker = session_picker_state(session_items(2), 0, None);
                picker.named_only = true;
                picker.refilter();
                app.session_picker = Some(picker);
            }),
        );
        push(
            "session picker with no sessions in the folder".to_owned(),
            app_with(|app| {
                let mut items = session_items(2);
                for item in &mut items {
                    item.cwd = Some(PathBuf::from("/work/other"));
                }
                let mut picker = session_picker_state(items, 0, None);
                picker.scope = SessionScope::Current;
                picker.refilter();
                picker.current_dir = Some(PathBuf::from("/work/project"));
                picker.refilter();
                app.session_picker = Some(picker);
            }),
        );
        push(
            "session picker with the open session".to_owned(),
            app_with(|app| {
                let mut items = session_items(2);
                items[1].display_name = Some("session 1".to_owned());
                let current = items[0].id;
                let mut picker = session_picker_state(items, 1, None);
                picker.current_session = Some(current);
                app.session_picker = Some(picker);
            }),
        );
        push(
            "session picker confirming a delete".to_owned(),
            app_with(|app| {
                let items = session_items(2);
                let deleted = items[1].id;
                let mut picker = session_picker_state(items, 1, None);
                picker.pending_delete = Some(deleted);
                app.session_picker = Some(picker);
            }),
        );

        for (label, selected) in SELECTIONS {
            push(
                format!("tree picker selected {label}"),
                app_with(|app| {
                    app.branch_picker = Some(BranchPicker {
                        session_id: SessionId::new(),
                        kind: BranchPickerKind::Tree,
                        items: tree_items(3),
                        selected,
                        tree: Some(session_tree(SessionTreeFilter::Default, "", false)),
                    });
                }),
            );
        }
        push(
            "tree picker filtered with no items".to_owned(),
            app_with(|app| {
                app.branch_picker = Some(BranchPicker {
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Tree,
                    items: Vec::new(),
                    selected: 0,
                    tree: Some(session_tree(SessionTreeFilter::UserOnly, "fix", true)),
                });
            }),
        );
        push(
            "tree picker scrolled".to_owned(),
            app_with(|app| {
                app.branch_picker = Some(BranchPicker {
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Tree,
                    items: tree_items(13),
                    selected: 12,
                    tree: Some(session_tree(SessionTreeFilter::All, "", false)),
                });
            }),
        );
        push(
            "tree picker label editor".to_owned(),
            app_with(|app| {
                app.branch_picker = Some(BranchPicker {
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Tree,
                    items: tree_items(3),
                    selected: 2,
                    tree: Some(session_tree(SessionTreeFilter::LabeledOnly, "", false)),
                });
                app.tree_label_edit = Some(TreeLabelEditor {
                    target: EntryId::new(),
                    text: "checkpoint".to_owned(),
                    cursor: 4,
                });
            }),
        );
        push(
            "fork picker".to_owned(),
            app_with(|app| {
                app.branch_picker = Some(BranchPicker {
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Fork,
                    items: fork_items(3),
                    selected: 1,
                    tree: None,
                });
            }),
        );

        for (label, selected) in [("first", 0usize), ("middle", 3), ("last", 6)] {
            push(
                format!("settings picker selected {label}"),
                app_with(|app| {
                    app.settings_picker = Some(SettingsPicker {
                        items: vec![
                            SettingsRow::Model,
                            SettingsRow::ThinkingLevel,
                            SettingsRow::Theme,
                            SettingsRow::AutoCompaction,
                            SettingsRow::AutoRetry,
                            SettingsRow::SteeringMode,
                            SettingsRow::FollowUpMode,
                        ],
                        selected,
                    });
                }),
            );
        }
        push(
            "settings picker with no items".to_owned(),
            app_with(|app| {
                app.settings_picker = Some(SettingsPicker {
                    items: Vec::new(),
                    selected: 0,
                })
            }),
        );
        push(
            "settings picker hidden behind the theme picker".to_owned(),
            app_with(|app| {
                app.settings_picker = Some(SettingsPicker {
                    items: vec![SettingsRow::Model, SettingsRow::Theme],
                    selected: 1,
                });
                app.theme_picker = Some(ThemePicker {
                    items: vec!["dark".to_owned(), "light".to_owned()],
                    selected: 0,
                });
            }),
        );

        for (label, selected) in SELECTIONS {
            push(
                format!("model picker selected {label}"),
                app_with(|app| {
                    app.current_model_value = Some("test-provider/model-1".to_owned());
                    app.model_picker = Some(app.model_picker_with(
                        model_items(3),
                        LineEditor::default(),
                        selected,
                    ));
                }),
            );
        }
        push(
            "model picker with no matches".to_owned(),
            app_with(|app| {
                app.model_picker =
                    Some(app.model_picker_with(model_items(3), LineEditor::at_end("zzzz"), 0));
            }),
        );
        push(
            "model picker scrolled".to_owned(),
            app_with(|app| {
                app.model_picker =
                    Some(app.model_picker_with(model_items(11), LineEditor::default(), 10));
            }),
        );
        push(
            "model picker without descriptions".to_owned(),
            app_with(|app| {
                app.model_picker = Some(app.model_picker_with(
                    vec![model_item("test-provider/model-0", "")],
                    LineEditor::default(),
                    0,
                ));
            }),
        );
        push(
            "model picker scoped".to_owned(),
            app_with(|app| {
                app.scoped_models =
                    scoped_models(&["test-provider/model-0", "test-provider/model-2"]);
                app.model_picker_scope = ModelScope::Scoped;
                app.model_picker =
                    Some(app.model_picker_with(model_items(4), LineEditor::default(), 1));
            }),
        );
        push(
            "model picker all beside a scope".to_owned(),
            app_with(|app| {
                app.scoped_models = scoped_models(&["test-provider/model-1"]);
                app.model_picker =
                    Some(app.model_picker_with(model_items(4), LineEditor::at_end("model"), 2));
            }),
        );
        push(
            "model picker with a long filter".to_owned(),
            app_with(|app| {
                app.model_picker = Some(app.model_picker_with(
                    model_items(3),
                    LineEditor::at_end("x".repeat(100)),
                    0,
                ));
            }),
        );

        for (label, selected) in SELECTIONS {
            push(
                format!("scoped models editor selected {label}"),
                app_with(|app| {
                    let items = scoped_items(3);
                    let enabled = items
                        .iter()
                        .filter(|item| item.key.ends_with("model-1"))
                        .map(|item| item.key.clone())
                        .collect();
                    app.scoped_models_editor = Some(ScopedModelsEditor {
                        items,
                        selected,
                        enabled_ids: Some(enabled),
                        dirty: false,
                    });
                }),
            );
        }
        push(
            "scoped models editor with no items".to_owned(),
            app_with(|app| {
                app.scoped_models_editor = Some(ScopedModelsEditor {
                    items: Vec::new(),
                    selected: 0,
                    enabled_ids: None,
                    dirty: false,
                });
            }),
        );
        push(
            "scoped models editor scrolled".to_owned(),
            app_with(|app| {
                app.scoped_models_editor = Some(ScopedModelsEditor {
                    items: scoped_items(11),
                    selected: 10,
                    enabled_ids: None,
                    dirty: true,
                });
            }),
        );

        push(
            "question interaction".to_owned(),
            app_with(|app| {
                app.state = RunState::AwaitingInteraction;
                app.interaction_choice = 1;
                app.interaction_input = "a custom answer\nwith a second line".to_owned();
                app.pending_interactions
                    .push_back(UiInteractionRequest::Remote {
                        id: 1,
                        kind: InteractionKind::Question {
                            question: "Which file should I edit?\nIt has two candidates."
                                .to_owned(),
                            choices: vec!["src/main.rs".to_owned(), "src/lib.rs".to_owned()],
                        },
                    });
            }),
        );
        push(
            "question interaction without choices".to_owned(),
            app_with(|app| {
                app.state = RunState::AwaitingInteraction;
                app.pending_interactions
                    .push_back(UiInteractionRequest::Remote {
                        id: 2,
                        kind: InteractionKind::Question {
                            question: "What next?".to_owned(),
                            choices: Vec::new(),
                        },
                    });
            }),
        );
        push(
            "permission interaction".to_owned(),
            app_with(|app| {
                app.state = RunState::AwaitingInteraction;
                app.interaction_choice = 2;
                app.pending_interactions
                    .push_back(UiInteractionRequest::Remote {
                        id: 3,
                        kind: InteractionKind::Permission {
                            tool_name: "write_file".to_owned(),
                            input: serde_json::json!({
                                "path": "src/main.rs",
                                "content": "fn main() {}\n"
                            }),
                        },
                    });
            }),
        );

        push(
            "login panel".to_owned(),
            app_with(login::open_test_auth_type_panel),
        );

        push(
            "every block at once".to_owned(),
            app_with(|app| {
                app.show_streaming_tool_details = true;
                app.streaming_tool_calls.insert(
                    0,
                    streaming_call("call-1", "write_file", "{ \"path\": \"a\" }"),
                );
                app.state = RunState::AwaitingInteraction;
                app.pending_interactions
                    .push_back(UiInteractionRequest::Remote {
                        id: 4,
                        kind: InteractionKind::Question {
                            question: "Continue?".to_owned(),
                            choices: vec!["yes".to_owned(), "no".to_owned()],
                        },
                    });
                app.thinking_selection = ThinkingSelection::Level(ThinkingLevel::High);
                app.thinking_picker = Some(thinking_picker());
                app.theme_picker = Some(ThemePicker {
                    items: vec!["dark".to_owned(), "light".to_owned(), "custom".to_owned()],
                    selected: 2,
                });
                app.session_picker = Some(session_picker_state(
                    session_items(12),
                    11,
                    Some(SessionRenameEditor {
                        session_id: SessionId::new(),
                        name: "renamed".to_owned(),
                        cursor: 3,
                    }),
                ));
                app.branch_picker = Some(BranchPicker {
                    session_id: SessionId::new(),
                    kind: BranchPickerKind::Tree,
                    items: tree_items(12),
                    selected: 11,
                    tree: Some(session_tree(SessionTreeFilter::NoTools, "refactor", true)),
                });
                app.tree_label_edit = Some(TreeLabelEditor {
                    target: EntryId::new(),
                    text: "label".to_owned(),
                    cursor: 5,
                });
                app.settings_picker = Some(SettingsPicker {
                    items: vec![SettingsRow::Model, SettingsRow::Theme],
                    selected: 0,
                });
                app.current_model_value = Some("test-provider/model-1".to_owned());
                app.model_picker =
                    Some(app.model_picker_with(model_items(4), LineEditor::at_end("model"), 3));
                app.scoped_models_editor = Some(ScopedModelsEditor {
                    items: scoped_items(12),
                    selected: 11,
                    enabled_ids: Some(Vec::new()),
                    dirty: false,
                });
                login::open_test_auth_type_panel(app);
            }),
        );
        push(
            "settings picker beside the other blocks".to_owned(),
            app_with(|app| {
                app.streaming_tool_calls
                    .insert(0, streaming_call("call-1", "bash", "{}"));
                app.state = RunState::AwaitingInteraction;
                app.pending_interactions
                    .push_back(UiInteractionRequest::Remote {
                        id: 5,
                        kind: InteractionKind::Permission {
                            tool_name: "bash".to_owned(),
                            input: serde_json::json!({ "command": "cargo test" }),
                        },
                    });
                app.settings_picker = Some(SettingsPicker {
                    items: vec![
                        SettingsRow::Theme,
                        SettingsRow::AutoRetry,
                        SettingsRow::FollowUpMode,
                    ],
                    selected: 2,
                });
                app.session_picker = Some(session_picker_state(session_items(2), 0, None));
                login::open_test_auth_type_panel(app);
            }),
        );

        cases
    }

    #[test]
    fn overlay_rows_match_the_frozen_ansi_overlay() {
        let cases = overlay_cases();
        assert_eq!(cases.len(), 54, "every overlay state stays covered");
        for (label, app) in cases {
            for width in WIDTHS {
                let legacy = legacy_transcript_overlay(&app, frame_width(width));
                let rows = overlay_lines(&transcript_overlay(&app, frame_width(width)), width);
                for body in BODIES {
                    let expected = wrap_text(&format!("{body}{legacy}"), width);
                    let mut lines = text::wrap_ansi(body, width);
                    lines.extend(rows.iter().cloned());
                    equivalence::assert_same_rows(
                        &format!("{label} · body {body:?} · width {width}"),
                        &lines,
                        &expected,
                        frame_width(width),
                    );
                }
            }
        }
    }

    fn rows_text(rows: &[Line<'static>]) -> Vec<String> {
        rows.iter().map(row_text).collect()
    }

    #[test]
    fn overlay_rows_are_reused_until_their_inputs_change() {
        init_test_theme();
        let mut app = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
            app.show_streaming_tool_details = true;
            app.streaming_tool_calls
                .insert(0, streaming_call("call", "bash", "{}"));
        });

        let first = rows_text(&transcript_dock(&app, 80, 80).0);
        let second = rows_text(&transcript_dock(&app, 80, 80).0);
        assert_eq!(first, second, "the same picker state paints the same dock");
        assert_eq!(
            app.overlay_rows.borrow().hits,
            1,
            "the second build reuses the cached dock rows"
        );
        let wider = rows_text(&transcript_dock(&app, 120, 120).0);
        assert_ne!(
            first, wider,
            "a width change rebuilds the wrapped dock rows"
        );

        let first = rows_text(&transcript_document(&app));
        let second = rows_text(&transcript_document(&app));
        assert_eq!(first, second);
        assert_eq!(
            app.overlay_rows.borrow().hits,
            2,
            "the unchanged document reuses its rows"
        );

        app.streaming_tool_calls
            .get_mut(&0)
            .expect("the streamed call")
            .arguments
            .push_str("\"command\":\"make\"");
        let changed = rows_text(&transcript_document(&app));
        assert_ne!(first, changed, "a tool-call delta rebuilds the document");
        assert_eq!(
            app.overlay_rows.borrow().hits,
            2,
            "no hit was counted for the rebuild"
        );

        let before = rows_text(&transcript_dock(&app, 80, 80).0);
        app.model_picker.as_mut().expect("the picker").selected = 1;
        let after = rows_text(&transcript_dock(&app, 80, 80).0);
        assert_ne!(before, after, "a selection change rebuilds the dock");
    }

    #[test]
    fn the_dock_row_cache_serves_the_login_panel() {
        let mut app = app_with(crate::login::open_test_auth_type_panel);
        let first = rows_text(&transcript_dock(&app, 80, 80).0);
        let second = rows_text(&transcript_dock(&app, 80, 80).0);
        assert_eq!(first, second, "the same login state paints the same dock");
        assert_eq!(
            app.overlay_rows.borrow().hits,
            1,
            "the login panel rows come from the dock cache"
        );

        let down = KeyEvent::new(KeyCode::Down, KeyModifiers::NONE);
        assert!(crate::login::handle_key(&mut app, down));
        let changed = rows_text(&transcript_dock(&app, 80, 80).0);
        assert_ne!(first, changed, "a login selection change rebuilds the dock");
        assert_eq!(
            app.overlay_rows.borrow().hits,
            1,
            "the changed login state is not served from the cache"
        );
    }

    #[test]
    fn a_current_model_change_rebuilds_the_dock_rows() {
        let mut app = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
            app.current_model_value = Some("test-provider/model-0".to_owned());
        });
        let before = rows_text(&transcript_dock(&app, 80, 80).0);
        let _ = rows_text(&transcript_dock(&app, 80, 80).0);
        assert_eq!(
            app.overlay_rows.borrow().hits,
            1,
            "the unchanged current model reuses the cached dock rows"
        );

        app.current_model_value = Some("test-provider/model-1".to_owned());
        let after = rows_text(&transcript_dock(&app, 80, 80).0);
        assert_ne!(before, after, "the check mark follows the current model");
        assert_eq!(
            app.overlay_rows.borrow().hits,
            1,
            "a current model change rebuilds the dock instead of reusing it"
        );
    }

    #[test]
    fn overlay_lines_drops_the_separator_blank_row() {
        let app = app_with(|app| {
            app.thinking_picker = Some(ThinkingPicker {
                items: ["low", "medium", "high"]
                    .into_iter()
                    .map(|level| model_item(level, ""))
                    .collect(),
                selected: 1,
            });
        });

        let overlay = transcript_overlay(&app, 80);
        assert_eq!(
            text::line_width(&overlay[0]),
            0,
            "the overlay opens with the separator blank row"
        );

        let rows = overlay_lines(&overlay, 80);
        assert_eq!(rows.len(), overlay.len() - 1);
        assert_eq!(
            row_text(&rows[0]),
            "── Thinking level ──",
            "the header starts the wrapped rows"
        );
    }

    #[test]
    fn overlay_lines_of_an_empty_overlay_has_no_rows() {
        assert!(overlay_lines(&[], 80).is_empty());
    }

    #[test]
    fn select_rows_use_pis_two_column_item_format() {
        init_test_theme();
        assert_eq!(
            row_text(&select_row("dark", "Dark theme", true, 80)),
            format!("→ dark{}Dark theme{}", " ".repeat(30), " ".repeat(34)),
            "the selected row is marked, starts the description column and is padded"
        );
        assert_eq!(
            row_text(&select_row("dark", "Dark theme", false, 80)),
            format!("  dark{}Dark theme", " ".repeat(30)),
            "an unselected row keeps the same label column"
        );
        assert_eq!(
            row_text(&select_row("dark", "Dark theme", false, 40)),
            format!("  dark{}", " ".repeat(28)),
            "a 40-column terminal leaves out the description column"
        );
        let selected = select_row("dark", "Dark theme", true, 40);
        assert_eq!(
            text::line_width(&selected),
            40,
            "the selected row is padded to the full width"
        );
        assert_eq!(
            row_text(&select_row(
                "a-long-label-that-overflows-the-column",
                "detail",
                false,
                20,
            )),
            "  a-long-label-that-",
            "a narrow terminal clips the label column and drops the description"
        );
        let narrow = select_row("dark", "Dark theme", true, 10);
        assert_eq!(text::line_width(&narrow), 10);
        assert_eq!(row_text(&narrow), "→ dark    ");
    }

    #[test]
    fn settings_rows_show_true_and_false_after_the_label_column() {
        init_test_theme();
        let app = app_with(|app| {
            app.auto_compaction_enabled = true;
            app.auto_retry_enabled = false;
            app.settings_picker = Some(SettingsPicker {
                items: vec![SettingsRow::AutoCompaction, SettingsRow::AutoRetry],
                selected: 0,
            });
        });
        let rows = settings_picker(&app, 80);
        assert_eq!(
            row_text(&rows[2]),
            "→ Auto-compact  true",
            "the selected row puts the cursor before the label and the value after it"
        );
        assert_eq!(
            row_text(&rows[3]),
            "  Auto-retry    false",
            "an unselected row pads the label, not the value, to the column"
        );
        assert_eq!(
            rows[2].spans[0].style,
            theme::fg("accent"),
            "the selected row paints the accent color"
        );
        assert_eq!(
            rows[3].spans[0].style,
            theme::fg("muted"),
            "every other row paints the muted color"
        );
    }

    #[test]
    fn settings_label_column_is_the_widest_label_capped_at_36_columns() {
        init_test_theme();
        assert_eq!(
            settings_label_width(["Auto-compact", "Auto-retry"].into_iter()),
            12,
            "the column is the widest label of the list"
        );
        let long = "x".repeat(40);
        assert_eq!(
            settings_label_width([long.as_str()].into_iter()),
            36,
            "a label wider than 36 columns does not push the value off the row"
        );
        assert_eq!(
            settings_row_content("Auto-compact", "true", 12, true, 80),
            "→ Auto-compact  true",
            "a label at the column width is followed by the two-space separator"
        );
        assert_eq!(
            settings_row_content("Auto-retry", "false", 12, false, 80),
            "  Auto-retry    false",
            "a shorter label is padded out to the column before the separator"
        );
        assert_eq!(
            settings_row_content("Auto-compact", "true", 36, false, 20),
            "  Auto-compact      ",
            "a narrow row clips the value instead of wrapping it"
        );
    }

    #[test]
    fn settings_description_wraps_below_the_list_in_the_dim_color() {
        init_test_theme();
        let app = app_with(|app| {
            app.settings_picker = Some(SettingsPicker {
                items: vec![SettingsRow::FullscreenExitOutput],
                selected: 0,
            });
        });
        let width = 60;
        let rows = settings_picker(&app, width);
        let descriptions =
            settings_description_lines(SettingsRow::FullscreenExitOutput.description(), width);
        assert!(
            descriptions.len() > 1,
            "the description wraps at 56 columns"
        );
        assert_eq!(
            text::line_width(&rows[3]),
            0,
            "the description starts one blank row below the list"
        );
        for (index, description) in descriptions.iter().enumerate() {
            let row = &rows[4 + index];
            assert_eq!(
                row_text(row),
                *description,
                "a wrapped row is the `  ` prefix plus one wrapped line"
            );
            assert!(description.starts_with("  "), "{description:?}");
            assert!(
                text::line_width(row) <= usize::from(width) - 2,
                "the wrapped row stays inside the width-4 column: {description:?}"
            );
            assert_eq!(
                row.spans[0].style,
                theme::fg("dim"),
                "the description paints the dim color"
            );
        }
        assert_eq!(
            descriptions
                .iter()
                .map(|description| description.trim())
                .collect::<Vec<_>>()
                .join(" "),
            SettingsRow::FullscreenExitOutput.description(),
            "the wrapped rows spell out the whole description"
        );
    }

    #[test]
    fn settings_footer_names_the_confirm_and_cancel_keys() {
        init_test_theme();
        let app = app_with(|app| {
            app.settings_picker = Some(SettingsPicker {
                items: vec![SettingsRow::Theme, SettingsRow::AutoCompaction],
                selected: 0,
            });
        });
        let rows = settings_picker(&app, 80);
        let footer = &rows[rows.len() - 2];
        assert_eq!(row_text(footer), "  Enter/Space to change · Esc to cancel");
        assert_eq!(footer.spans[0].style, theme::fg("dim"));
        assert_eq!(
            text::line_width(&rows[rows.len() - 1]),
            0,
            "the footer sits before the block's trailing blank row"
        );
    }

    #[test]
    fn model_picker_marks_the_default_model() {
        init_test_theme();
        let app = app_with(|app| {
            app.default_model_value = Some("test-provider/model-1".to_owned());
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 80);
        let default_row = rows
            .iter()
            .find(|row| row_text(row).contains("model-1 [test-provider]"))
            .expect("the default model row is visible");
        assert!(
            row_text(default_row).trim_end().ends_with("· default"),
            "the default marker trails the provider badge: {:?}",
            row_text(default_row)
        );
        let other_row = rows
            .iter()
            .find(|row| row_text(row).contains("model-0 [test-provider]"))
            .expect("the other model row is visible");
        assert!(
            !row_text(other_row).contains("default"),
            "only the default model carries the marker: {:?}",
            row_text(other_row)
        );

        let app = app_with(|app| {
            app.default_model_value = Some("test-provider/model-0".to_owned());
            app.model_picker = Some(app.model_picker_with(
                vec![model_item("test-provider/model-0", "")],
                LineEditor::default(),
                0,
            ));
        });
        let rows = model_picker(&app, 80);
        assert!(
            row_text(&rows[4]).trim_end().ends_with("default"),
            "an empty description becomes the default marker: {:?}",
            row_text(&rows[4])
        );
        assert!(
            !row_text(&rows[4]).contains('('),
            "an empty name omits the parentheses: {:?}",
            row_text(&rows[4])
        );
    }

    #[test]
    fn model_picker_rows_use_model_id_name_provider_and_default_marker() {
        init_test_theme();
        let app = app_with(|app| {
            app.current_model_value = Some("test-provider/model-0".to_owned());
            app.default_model_value = Some("test-provider/model-1".to_owned());
            app.model_picker = Some(app.model_picker_with(
                vec![
                    model_item("test-provider/model-0", "Model 0"),
                    model_item("test-provider/model-1", "Fancy Model"),
                    model_item("test-provider/org/model-2", "Org Model 2"),
                ],
                LineEditor::default(),
                1,
            ));
        });
        let rows = model_picker(&app, 80);

        assert_eq!(
            row_text(&rows[4]),
            "  ✓ model-0 [test-provider]",
            "the current model leads, and a name that only restates its id is left out"
        );
        assert_eq!(
            row_text(&rows[5]).trim_end(),
            "→   model-1 (Fancy Model) [test-provider] · default",
            "a distinct name sits in parentheses and the default marker trails the badge"
        );
        assert_eq!(
            row_text(&rows[6]),
            "    org/model-2 [test-provider]",
            "the model id is everything after the first slash, whose name restates it"
        );
    }

    #[test]
    fn model_picker_tail_rows_show_the_selected_model_name() {
        init_test_theme();
        let app = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::default(), 1));
        });
        let rows = model_picker(&app, 80);
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        let name_row = body
            .iter()
            .position(|row| row.starts_with("  Model Name: "))
            .expect("the tail carries the selected model name");
        assert_eq!(body[name_row], "  Model Name: Model 1");
        assert_eq!(
            rows[name_row].spans[0].style,
            theme::fg("muted"),
            "the model name row is muted"
        );
        assert!(
            body[name_row + 1].starts_with("  type filter")
                && body[name_row + 1].ends_with("cancel"),
            "the model name row sits above the footer: {:?}",
            body[name_row + 1]
        );

        let app = app_with(|app| {
            app.model_picker = Some(app.model_picker_with(Vec::new(), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 80);
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        assert!(
            !body.iter().any(|row| row.contains("Model Name:")),
            "an empty list has no model name row: {body:?}"
        );
        assert!(
            body.iter().any(|row| row == "  No matching models"),
            "the empty list keeps its own row: {body:?}"
        );
    }

    #[test]
    fn model_picker_tail_rows_show_the_catalog_refresh_state() {
        init_test_theme();
        let app = app_with(|app| {
            app.model_catalog_refresh = Some(ModelCatalogRefreshRequest {
                request_id: 1,
                provider: "test-provider".to_owned(),
            });
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 80);
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        let refreshing = body
            .iter()
            .position(|row| row == "  Refreshing model catalogs…")
            .expect("the refresh in flight is listed");
        assert_eq!(
            rows[refreshing].spans[0].style,
            theme::fg("muted"),
            "the refresh row is muted"
        );

        let app = app_with(|app| {
            app.status = "Model catalog refresh failed: network unavailable".to_owned();
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 80);
        let failed = rows
            .iter()
            .find(|row| row_text(row).starts_with("Model catalog refresh failed"))
            .expect("the failure is listed");
        assert_eq!(
            row_text(failed),
            "Model catalog refresh failed: network unavailable"
        );
        assert_eq!(
            failed.spans[0].style,
            theme::fg("error"),
            "the failure row is painted in the error color"
        );
    }

    #[test]
    fn model_picker_warns_without_a_scoped_model_list() {
        init_test_theme();
        let app = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 120);
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        assert_eq!(
            body[2], "Only showing models from configured providers. Use /login to add providers.",
            "the picker warns above the query when the session has no scoped list"
        );
        assert_eq!(
            rows[2].spans[0].style,
            theme::fg("warning"),
            "the warning is painted in the warning color"
        );
        assert!(
            !body.iter().any(|row| row.contains("Scope:")),
            "a session without a scoped list shows no scope row: {body:?}"
        );
    }

    #[test]
    fn model_picker_scope_row_has_no_indent() {
        init_test_theme();
        let app = app_with(|app| {
            app.scoped_models = scoped_models(&["test-provider/model-0", "test-provider/model-1"]);
            app.model_picker_scope = ModelScope::All;
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 80);
        assert_eq!(row_text(&rows[2]), "Scope: all | scoped");
        assert!(
            !rows
                .iter()
                .any(|row| row_text(row).contains("configured providers")),
            "a session with a scoped list keeps the scope row instead of the warning"
        );
    }

    #[test]
    fn model_picker_filter_row_renders_a_block_cursor_and_clips_to_width() {
        init_test_theme();
        let app = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::at_end("mod"), 0));
        });
        let rows = model_picker(&app, 80);
        let row = query_row(&rows);
        assert_eq!(row_text(row), "> mod ");
        let cursor = row.spans.last().expect("the cursor space is a span");
        assert_eq!(cursor.content.as_ref(), " ");
        assert!(
            cursor.style.add_modifier.contains(Modifier::REVERSED),
            "the cursor space is reverse video: {:?}",
            cursor.style
        );

        let app = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::at_end("x".repeat(100)), 0));
        });
        let rows = model_picker(&app, 20);
        let row = query_row(&rows);
        assert_eq!(
            text::line_width(row),
            20,
            "the input stays on one row and clips to the width"
        );
        assert!(
            row.spans
                .last()
                .is_some_and(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
            "the clipped input still ends with the cursor"
        );
    }

    /// The query row of a picker: the first row whose text opens with the shared `> ` prompt.
    fn query_row<'a>(rows: &'a [Line<'a>]) -> &'a Line<'a> {
        rows.iter()
            .find(|row| row_text(row).starts_with("> "))
            .expect("the picker paints a query row")
    }

    #[test]
    fn picker_query_rows_paint_the_cursor_at_the_cursor() {
        init_test_theme();

        let model = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::at("abc", 1), 0));
        });
        let rows = model_picker(&model, 40);
        let row = query_row(&rows);
        assert_eq!(row_text(row), "> abc");
        assert_eq!(row.spans[2].content.as_ref(), "b");
        assert!(
            row.spans[2].style.add_modifier.contains(Modifier::REVERSED),
            "the grapheme under the cursor is the block: {row:?}"
        );

        let session = app_with(|app| {
            let mut picker = session_picker_state(session_items(2), 0, None);
            picker.query = LineEditor::at("abc", 1);
            picker.refilter();
            app.session_picker = Some(picker);
        });
        let rows = session_picker(&session, 40);
        let row = query_row(&rows);
        assert_eq!(row_text(row), "> abc");
        assert_eq!(row.spans[2].content.as_ref(), "b");
        assert!(
            row.spans[2].style.add_modifier.contains(Modifier::REVERSED),
            "the session query cursor splits the text at its index: {row:?}"
        );

        let mut tree_state = session_tree(SessionTreeFilter::Default, "abc", false);
        tree_state.search_query = LineEditor::at("abc", 1);
        let tree = tree_picker_app(tree_items(2), 0, tree_state);
        let rows = branch_picker(&tree, 40);
        let row = query_row(&rows);
        assert_eq!(row_text(row), "> abc");
        assert_eq!(row.spans[2].content.as_ref(), "b");
        assert!(
            row.spans[2].style.add_modifier.contains(Modifier::REVERSED),
            "the tree query cursor splits the text at its index: {row:?}"
        );
    }

    #[test]
    fn picker_query_rows_pan_long_queries_to_keep_the_cursor_visible() {
        init_test_theme();
        let long = "0123456789".repeat(6);

        let model = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::at_end(long.clone()), 0));
        });
        let rows = model_picker(&model, 20);
        let row = query_row(&rows);
        assert_eq!(text::line_width(row), 20, "the query row stays on one row");
        assert!(
            !row_text(row).starts_with("> 0123"),
            "the head of the query scrolls out to keep the cursor visible: {:?}",
            row_text(row)
        );
        assert!(
            row.spans
                .last()
                .is_some_and(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
            "the cursor stays at the end of the scrolled row"
        );

        let model = app_with(|app| {
            app.model_picker =
                Some(app.model_picker_with(model_items(2), LineEditor::at(long.clone(), 0), 0));
        });
        let rows = model_picker(&model, 20);
        let row = query_row(&rows);
        assert_eq!(text::line_width(row), 20);
        assert!(
            row_text(row).starts_with("> 0123456789"),
            "the cursor at the start keeps the head of the query: {:?}",
            row_text(row)
        );

        let session = app_with(|app| {
            let mut picker = session_picker_state(session_items(2), 0, None);
            picker.query = LineEditor::at_end(long.clone());
            picker.refilter();
            app.session_picker = Some(picker);
        });
        let rows = session_picker(&session, 20);
        let row = query_row(&rows);
        assert_eq!(text::line_width(row), 20);
        assert!(
            !row_text(row).starts_with("> 0123"),
            "the session query pan keeps the cursor visible: {:?}",
            row_text(row)
        );

        let mut tree_state = session_tree(SessionTreeFilter::Default, "", false);
        tree_state.search_query = LineEditor::at_end(long);
        let tree = tree_picker_app(tree_items(2), 0, tree_state);
        let rows = branch_picker(&tree, 20);
        let row = query_row(&rows);
        assert_eq!(text::line_width(row), 20);
        assert!(
            !row_text(row).starts_with("> 0123"),
            "the tree query pan keeps the cursor visible: {:?}",
            row_text(row)
        );
    }

    #[test]
    fn model_picker_scope_lists_only_scoped_models() {
        init_test_theme();
        let app = app_with(|app| {
            app.scoped_models = scoped_models(&["test-provider/model-0", "test-provider/model-2"]);
            app.model_picker_scope = ModelScope::Scoped;
            app.model_picker =
                Some(app.model_picker_with(model_items(4), LineEditor::default(), 0));
        });
        let rows = model_picker(&app, 80);
        assert_eq!(row_text(&rows[2]), "Scope: all | scoped");
        assert_eq!(row_text(&rows[3]), ">  ");
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        assert!(
            body.iter()
                .any(|row| row.contains("model-0 [test-provider]"))
                && body
                    .iter()
                    .any(|row| row.contains("model-2 [test-provider]")),
            "the scoped models stay listed: {body:?}"
        );
        assert!(
            !body
                .iter()
                .any(|row| row.contains("model-1") || row.contains("model-3")),
            "models outside the scope are hidden: {body:?}"
        );
    }

    #[test]
    fn session_picker_query_and_scope_filter_the_rows() {
        init_test_theme();
        let mut items = session_items(3);
        items[0].cwd = Some(PathBuf::from("/work/other"));
        for item in items.iter_mut().skip(1) {
            item.cwd = Some(PathBuf::from("/work/project"));
        }
        let mut picker = session_picker_state(items, 0, None);
        picker.query = LineEditor::at_end("SESSION 2");
        picker.refilter();
        picker.scope = SessionScope::Current;
        picker.refilter();
        picker.current_dir = Some(PathBuf::from("/work/project"));
        picker.refilter();
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 80);
        let body = rows.iter().map(row_text).collect::<Vec<_>>();
        assert!(
            body[5].starts_with("› session 2"),
            "the filtered match is the selected row: {:?}",
            body[5]
        );
        assert!(
            !body
                .iter()
                .any(|row| row.contains("session 0") || row.contains("session 1")),
            "the scope and query hide the other sessions: {body:?}"
        );
    }

    #[test]
    fn session_picker_header_keeps_the_title_on_the_left_and_the_status_on_the_right() {
        init_test_theme();
        let mut picker = session_picker_state(session_items(1), 0, None);
        picker.scope = SessionScope::Current;
        picker.refilter();
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 100);
        let title = "Resume Session (Current Folder)";
        let status = "◉ Current Folder | ○ All  Name: All  Sort: Recent";
        let header = row_text(&rows[1]);
        assert_eq!(
            header,
            format!(
                "{title}{}{status}",
                " ".repeat(100 - display_width(title) - display_width(status))
            ),
            "the title opens the row and the status fills its right edge"
        );
        assert_eq!(
            text::line_width(&rows[1]),
            100,
            "the status ends at the terminal's right edge"
        );
        assert_eq!(rows[1].spans[0].content.as_ref(), title);
        assert!(
            rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD),
            "pi bolds the title"
        );
        assert_eq!(rows[1].spans[0].style.fg, theme::fg("accent").fg);
        assert!(
            header.ends_with("Name: All  Sort: Recent"),
            "the header names the name filter and the sort: {header:?}"
        );
    }

    #[test]
    fn session_picker_header_names_the_active_scope_name_filter_and_sort() {
        init_test_theme();
        let mut picker = session_picker_state(session_items(1), 0, None);
        picker.sort = SessionSort::Name;
        picker.refilter();
        picker.named_only = true;
        picker.refilter();
        let app = app_with(|app| app.session_picker = Some(picker));
        let header = row_text(&session_picker(&app, 120)[1]);
        assert!(
            header.starts_with("Resume Session (All)")
                && header.ends_with("○ Current Folder | ◉ All  Name: Named  Sort: Name"),
            "the scope title and the status follow the picker's state: {header:?}"
        );
    }

    #[test]
    fn session_picker_hint_rows_name_the_keymap_keys() {
        init_test_theme();
        let picker = session_picker_state(session_items(1), 0, None);
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 100);
        assert_eq!(
            row_text(&rows[2]),
            "↑↓ select · Tab scope · Ctrl+N named · Ctrl+P path · Ctrl+S sort · Ctrl+D delete",
            "the first hint row walks and filters the list"
        );
        assert_eq!(
            row_text(&rows[3]),
            "Enter open · Ctrl+R rename · Esc cancel",
            "the second hint row carries the actions"
        );
        assert_eq!(rows[3].spans[0].style.fg, theme::fg("muted").fg);
    }

    /// Two picker items: the open session with a file and an age of a minute, and an older
    /// session without a display name or a file.
    fn aged_session_items(current: SessionId) -> Vec<SessionPickerItem> {
        let now_ms = unix_now_ms();
        vec![
            SessionPickerItem {
                id: current,
                name: "current session".to_owned(),
                display_name: Some("current session".to_owned()),
                entries: 5,
                cwd: None,
                last_message_at_ms: Some(now_ms - 90_000),
                path: Some(PathBuf::from("/work/.vanora/sessions/current.jsonl")),
            },
            SessionPickerItem {
                id: SessionId::new(),
                name: "older session".to_owned(),
                display_name: None,
                entries: 2,
                cwd: None,
                last_message_at_ms: Some(now_ms - 30 * 60_000),
                path: None,
            },
        ]
    }

    #[test]
    fn session_picker_rows_put_the_cursor_first_and_the_stats_last() {
        init_test_theme();
        let current = SessionId::new();
        let mut picker = session_picker_state(aged_session_items(current), 0, None);
        picker.current_session = Some(current);
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 80);
        let selected = row_text(&rows[5]);
        assert_eq!(
            selected,
            format!("› current session{}5 1m", " ".repeat(80 - 2 - 15 - 4)),
            "the selected row opens with the cursor and ends with its stats"
        );
        let other = row_text(&rows[6]);
        assert_eq!(
            other,
            format!("  older session{}2 30m", " ".repeat(80 - 2 - 13 - 5)),
            "an unselected row keeps the two-column cursor gap"
        );
        assert_eq!(
            rows[6].spans.len(),
            4,
            "the unselected row paints the cursor gap, the name, the spacing, and the stats"
        );
        assert!(
            !other.contains('›'),
            "the open-session marker is a colour, not a character: {other:?}"
        );
    }

    #[test]
    fn session_picker_rows_colour_the_name_by_its_state() {
        init_test_theme();
        let current = SessionId::new();
        let mut items = aged_session_items(current);
        items.push(SessionPickerItem {
            id: SessionId::new(),
            name: "named session".to_owned(),
            display_name: Some("named session".to_owned()),
            entries: 1,
            cwd: None,
            last_message_at_ms: None,
            path: None,
        });
        let mut picker = session_picker_state(items, 0, None);
        picker.current_session = Some(current);
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 80);
        let selected = &rows[5];
        assert_eq!(
            selected.spans[0].style.fg,
            theme::fg("accent").fg,
            "the cursor takes the accent colour"
        );
        assert_eq!(
            selected.spans[1].style.fg,
            theme::fg("accent").fg,
            "the open session's name takes the accent colour"
        );
        assert!(
            selected.spans[1]
                .style
                .add_modifier
                .contains(Modifier::BOLD),
            "the selected row bolds its name"
        );
        assert!(
            selected
                .spans
                .iter()
                .all(|span| span.style.bg == theme::bg("selectedBg").bg),
            "the selected band covers every span of the row"
        );
        assert_eq!(
            selected.spans.last().map(|span| span.style.fg),
            Some(theme::fg("dim").fg),
            "the stats take the dim colour"
        );
        let other = &rows[6];
        assert_eq!(
            other.spans[0].style.fg,
            theme::style(None, None).fg,
            "an unselected row paints no cursor"
        );
        assert_eq!(
            other.spans[0].style.bg,
            theme::style(None, None).bg,
            "an unselected row paints no band"
        );
        let named = rows[7].spans[1].clone();
        assert_eq!(
            named.style.fg,
            theme::fg("warning").fg,
            "a name the user set takes the warning colour"
        );
        assert!(
            !named.style.add_modifier.contains(Modifier::BOLD),
            "the unselected name keeps its weight"
        );
    }

    #[test]
    fn session_picker_all_scope_prefixes_the_working_directory() {
        init_test_theme();
        let mut items = aged_session_items(SessionId::new());
        items[1].cwd = Some(PathBuf::from("/work/project"));
        let picker = session_picker_state(items, 0, None);
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 120);
        assert!(
            row_text(&rows[6]).ends_with("/work/project 2 30m"),
            "the all scope shows the folder in front of the stats: {:?}",
            row_text(&rows[5])
        );
        assert!(
            !row_text(&rows[6]).contains("/work/project /work/project"),
            "a row without a folder keeps the stats alone: {:?}",
            row_text(&rows[5])
        );
    }

    #[test]
    fn session_picker_path_toggle_prefixes_the_session_file() {
        init_test_theme();
        let mut picker = session_picker_state(aged_session_items(SessionId::new()), 0, None);
        picker.show_path = true;
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 120);
        let current_row = row_text(&rows[5]);
        assert!(
            current_row.ends_with("/work/.vanora/sessions/current.jsonl 5 1m"),
            "the path leads the stats instead of replacing the age: {current_row:?}"
        );
        assert!(
            row_text(&rows[6]).ends_with("2 30m"),
            "a session without a file keeps the stats: {:?}",
            row_text(&rows[5])
        );
    }

    #[test]
    fn session_picker_empty_states_name_the_key_that_widens_the_list() {
        init_test_theme();
        let mut picker = session_picker_state(session_items(2), 0, None);
        picker.named_only = true;
        picker.refilter();
        let app = app_with(|app| app.session_picker = Some(picker));
        assert_eq!(
            row_text(&session_picker(&app, 80)[5]),
            "  No named sessions found. Press Ctrl+N to show all.",
            "the named filter names the key that drops it"
        );

        let mut picker = session_picker_state(session_items(2), 0, None);
        picker.scope = SessionScope::Current;
        picker.refilter();
        picker.current_dir = Some(PathBuf::from("/work/project"));
        picker.refilter();
        let app = app_with(|app| app.session_picker = Some(picker));
        assert_eq!(
            row_text(&session_picker(&app, 80)[5]),
            "  No sessions in current folder. Press Tab to view all.",
            "the current scope names the key that widens it"
        );

        let app =
            app_with(|app| app.session_picker = Some(session_picker_state(Vec::new(), 0, None)));
        assert_eq!(
            row_text(&session_picker(&app, 80)[5]),
            "  No sessions found",
            "an empty all-scope list only says it is empty"
        );
    }

    #[test]
    fn session_picker_delete_confirmation_colours_the_row_and_asks() {
        init_test_theme();
        let items = aged_session_items(SessionId::new());
        let id = items[1].id;
        let mut picker = session_picker_state(items, 1, None);
        picker.pending_delete = Some(id);
        let app = app_with(|app| app.session_picker = Some(picker));

        let rows = session_picker(&app, 120);
        assert!(
            row_text(&rows[1]).starts_with("Resume Session (All)"),
            "the header keeps naming the scope: {:?}",
            row_text(&rows[1])
        );
        assert_eq!(
            row_text(&rows[2]),
            "Delete session? Enter confirm · Esc cancel",
            "the first hint row asks for the confirmation"
        );
        assert_eq!(rows[2].spans[0].style.fg, theme::fg("error").fg);
        assert_eq!(row_text(&rows[3]), "", "the second hint row is empty");
        let pending = &rows[6];
        assert_eq!(
            pending.spans[1].style.fg,
            theme::fg("error").fg,
            "the pending session's name takes the error colour"
        );
        assert_eq!(
            pending.spans.last().map(|span| span.style.fg),
            Some(theme::fg("error").fg),
            "the pending session's stats take the error colour"
        );
    }

    /// An app with the tree picker open over `items` and `tree`.
    fn tree_picker_app(
        items: Vec<BranchPickerItem>,
        selected: usize,
        tree: SessionTreeState,
    ) -> App {
        app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                session_id: SessionId::new(),
                kind: BranchPickerKind::Tree,
                items,
                selected,
                tree: Some(tree),
            });
        })
    }

    /// The index of the tree's selected row.
    fn tree_first_item_index(rows: &[Line<'_>]) -> usize {
        rows.iter()
            .position(|row| row_text(row).starts_with("› "))
            .expect("the tree paints a selected row")
    }

    #[test]
    fn tree_header_renders_the_title_help_and_search_line() {
        init_test_theme();
        let app = tree_picker_app(
            tree_items(3),
            0,
            session_tree(SessionTreeFilter::Default, "", false),
        );
        let rows = branch_picker(&app, 240);

        assert_eq!(
            row_text(&rows[1]),
            "  Session Tree",
            "pi's title sits over the tree instead of a bordered header"
        );
        assert_eq!(rows[1].spans[0].style.fg, theme::fg("accent").fg);
        assert!(
            rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD),
            "the title is bold"
        );

        assert_eq!(
            row_text(&rows[2]),
            "  type to search · Up/Down move · PageUp/PageDown page · Alt+Left/Alt+Right fold · Shift+L label · Shift+T label times · Ctrl+O filter · Enter open · Esc cancel",
            "the help row carries the tree keys in pi's `keys label` shape"
        );
        assert_eq!(rows[2].spans[0].style.fg, theme::fg("muted").fg);

        assert_eq!(
            row_text(&rows[3]),
            ">  ",
            "the search line is the shared `> ` query row with its cursor"
        );
        assert!(
            rows[3]
                .spans
                .last()
                .is_some_and(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
            "the search line paints the reversed cursor while the tree has the focus"
        );

        let app = tree_picker_app(
            tree_items(3),
            0,
            session_tree(SessionTreeFilter::Default, "fix", false),
        );
        let rows = branch_picker(&app, 240);
        assert_eq!(row_text(&rows[3]), "> fix ");
        assert_eq!(
            rows[3].spans[1].content.as_ref(),
            "fix",
            "the query follows the prompt"
        );

        let app = app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                session_id: SessionId::new(),
                kind: BranchPickerKind::Tree,
                items: tree_items(3),
                selected: 0,
                tree: Some(session_tree(SessionTreeFilter::Default, "", false)),
            });
            app.tree_label_edit = Some(TreeLabelEditor {
                target: EntryId::new(),
                text: "checkpoint".to_owned(),
                cursor: 4,
            });
        });
        let rows = branch_picker(&app, 240);
        assert!(
            !rows[3]
                .spans
                .last()
                .is_some_and(|span| span.style.add_modifier.contains(Modifier::REVERSED)),
            "the label editor takes the focus away from the search line"
        );
    }

    #[test]
    fn tree_help_wraps_instead_of_clipping_a_narrow_terminal() {
        init_test_theme();
        let app = tree_picker_app(
            tree_items(3),
            0,
            session_tree(SessionTreeFilter::Default, "", false),
        );
        let rows = branch_picker(&app, 60);
        let help = rows
            .iter()
            .map(row_text)
            .filter(|row| row.contains("move") || row.contains("fold") || row.contains("cancel"))
            .collect::<Vec<_>>();
        assert!(
            help.len() > 1,
            "the help wraps instead of clipping: {help:?}"
        );
        for row in &help {
            assert!(
                display_width(row) <= 60,
                "a wrapped help row stays inside the width: {row:?}"
            );
            assert!(row.starts_with("  "), "every help row keeps the indent");
        }
        let joined = rows.iter().map(row_text).collect::<Vec<_>>().join(" ");
        for expected in [
            "Up/Down move",
            "Alt+Left/Alt+Right fold",
            "Shift+T label times",
            "Esc cancel",
        ] {
            assert!(joined.contains(expected), "the help carries {expected:?}");
        }
    }

    #[test]
    fn tree_rows_paint_the_gutter_connector_fold_and_active_path() {
        init_test_theme();
        let mut deep = tree_item("│   ├⊟ ", "", None);
        let BranchPickerRow::Tree(row) = &mut deep.row else {
            panic!("the fixture is a tree row");
        };
        row.on_active_path = true;
        row.label = Some("checkpoint".to_owned());
        row.label_timestamp = Some("12:34".to_owned());
        row.content = vec![
            TreeTextRun {
                text: "assistant: ".to_owned(),
                foreground: Some("success"),
            },
            TreeTextRun {
                text: "done".to_owned(),
                foreground: None,
            },
        ];
        let mut folded_root = tree_item("", "user: hello", Some("accent"));
        let BranchPickerRow::Tree(root_row) = &mut folded_root.row else {
            panic!("the fixture is a tree row");
        };
        root_row.fold_marker = "⊞ ";
        root_row.on_active_path = true;
        let app = tree_picker_app(
            vec![deep, folded_root],
            0,
            session_tree(SessionTreeFilter::Default, "", false),
        );

        let rows = branch_picker(&app, 120);
        let first = tree_first_item_index(&rows);
        assert_eq!(
            row_text(&rows[first]),
            "› │   ├⊟ • [checkpoint] 12:34 assistant: done",
            "the row keeps pi's gutter, connector, fold marker, path marker, label, and timestamp"
        );
        assert_eq!(
            rows[first].spans[0].style.fg,
            theme::fg("accent").fg,
            "the cursor takes the accent colour"
        );
        assert_eq!(
            rows[first].spans[1].style.fg,
            theme::fg("dim").fg,
            "the indentation takes the dim colour"
        );
        assert_eq!(
            row_text(&rows[first + 1]),
            "  ⊞ • user: hello",
            "a folded root carries its fold marker without a connector"
        );
    }

    #[test]
    fn tree_selected_row_takes_the_selected_background_and_bold_entry_text() {
        init_test_theme();
        let app = tree_picker_app(
            vec![
                tree_item("├─ ", "user: hello", Some("accent")),
                tree_item("└─ ", "second entry", None),
            ],
            0,
            session_tree(SessionTreeFilter::Default, "", false),
        );
        let rows = branch_picker(&app, 80);
        let first = tree_first_item_index(&rows);

        assert!(
            rows[first]
                .spans
                .iter()
                .all(|span| span.style.bg == theme::bg("selectedBg").bg),
            "every span of the selected row takes pi's selected background"
        );
        assert!(
            rows[first]
                .spans
                .last()
                .is_some_and(|span| span.style.add_modifier.contains(Modifier::BOLD)),
            "the selected entry text is bold"
        );
        assert!(
            text::line_width(&rows[first]) < 80,
            "pi bands the selected row's text instead of padding it to the width"
        );
        assert!(
            rows[first + 1]
                .spans
                .iter()
                .all(|span| span.style.bg != theme::bg("selectedBg").bg),
            "an unselected row keeps the terminal background"
        );
        assert_eq!(row_text(&rows[first + 1]), "  └─ second entry");
    }

    #[test]
    fn tree_rows_pan_horizontally_instead_of_clipping_the_entry_text() {
        init_test_theme();
        let prefix = format!("{}├─ ", "│   ".repeat(12));
        let deep = tree_item(&prefix, "deep entry", None);
        let shallow = tree_item("", "shallow entry", None);
        let app = tree_picker_app(
            vec![shallow, deep],
            1,
            session_tree(SessionTreeFilter::Default, "", false),
        );

        let rows = branch_picker(&app, 40);
        let deep_row = &rows[tree_first_item_index(&rows)];
        assert!(
            row_text(deep_row).starts_with("› "),
            "the fixed gutter stays visible while the body pans"
        );
        assert!(
            row_text(deep_row).contains("deep entry"),
            "the panned row keeps the entry text: {:?}",
            row_text(deep_row)
        );
        assert!(
            !row_text(deep_row).contains(&prefix),
            "the body panned left instead of clipping the entry text"
        );
        assert!(
            display_width(&row_text(deep_row)) <= 40,
            "the panned row stays inside the width"
        );

        let app = tree_picker_app(
            vec![tree_item("", "shallow entry", None)],
            0,
            session_tree(SessionTreeFilter::Default, "", false),
        );
        let rows = branch_picker(&app, 40);
        let first = tree_first_item_index(&rows);
        assert_eq!(
            row_text(&rows[first]),
            "› shallow entry",
            "a selected row whose body fits keeps the whole body"
        );
    }

    #[test]
    fn tree_counter_and_empty_state_carry_the_filter_labels() {
        init_test_theme();
        let app = tree_picker_app(
            tree_items(3),
            1,
            session_tree(SessionTreeFilter::NoTools, "", false),
        );
        let rows = branch_picker(&app, 80);
        assert_eq!(
            row_text(&rows[rows.len() - 2]),
            "  (2/3) [no-tools]",
            "the count row carries the filter instead of the title"
        );
        assert!(
            !row_text(&rows[1]).contains("no-tools"),
            "the title only names the panel"
        );

        let app = tree_picker_app(
            tree_items(3),
            0,
            session_tree(SessionTreeFilter::LabeledOnly, "", true),
        );
        let rows = branch_picker(&app, 80);
        assert_eq!(
            row_text(&rows[rows.len() - 2]),
            "  (1/3) [labeled] [+label time]"
        );

        let app = tree_picker_app(
            Vec::new(),
            0,
            session_tree(SessionTreeFilter::UserOnly, "fix", false),
        );
        let rows = branch_picker(&app, 80);
        assert_eq!(
            row_text(&rows[rows.len() - 3]),
            "  No entries found",
            "the empty state uses pi's wording"
        );
        assert_eq!(row_text(&rows[rows.len() - 2]), "  (0/0) [user]");
    }

    /// Asserts the second-to-last row of a picker block is its footer hint and that every
    /// expected key or step is on it, with the block's trailing blank row still after it.
    fn assert_panel_hint(label: &str, rows: &[Line<'_>], expected: &[&str]) {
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

    #[test]
    fn every_picker_names_its_keys() {
        init_test_theme();

        let thinking = app_with(|app| app.thinking_picker = Some(thinking_picker()));
        let rows = super::thinking_picker(&thinking, 240);
        assert_panel_hint(
            "thinking",
            &rows,
            &["Up/Down select", "Enter apply", "Esc cancel"],
        );
        assert!(
            row_text(&rows[2]).starts_with("→ "),
            "the thinking list keeps the select cursor: {:?}",
            row_text(&rows[2])
        );

        let theme = app_with(|app| {
            app.theme_picker = Some(ThemePicker {
                items: vec!["dark".to_owned(), "light".to_owned()],
                selected: 0,
            });
        });
        let rows = theme_picker(&theme, 240);
        assert_panel_hint(
            "theme",
            &rows,
            &["Up/Down preview", "Enter save", "Esc cancel"],
        );
        assert!(
            row_text(&rows[2]).starts_with("→ "),
            "the theme list keeps the select cursor: {:?}",
            row_text(&rows[2])
        );

        // The session picker is the one panel whose keys sit in the header's hint rows, the way
        // pi writes them, instead of in a footer.
        let session = app_with(|app| {
            app.session_picker = Some(session_picker_state(session_items(3), 0, None));
        });
        let rows = session_picker(&session, 240);
        assert_eq!(
            row_text(&rows[2]),
            "↑↓ select · Tab scope · Ctrl+N named · Ctrl+P path · Ctrl+S sort · Ctrl+D delete",
            "the first hint row carries the walk and the filters"
        );
        assert_eq!(
            row_text(&rows[3]),
            "Enter open · Ctrl+R rename · Esc cancel",
            "the second hint row carries the actions"
        );
        assert!(
            row_text(&rows[5]).starts_with("› "),
            "the session list paints the thread cursor: {:?}",
            row_text(&rows[5])
        );

        let tree = app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                session_id: SessionId::new(),
                kind: BranchPickerKind::Tree,
                items: tree_items(3),
                selected: 0,
                tree: Some(session_tree(SessionTreeFilter::Default, "", false)),
            });
        });
        let rows = branch_picker(&tree, 240);
        // The tree is the one panel whose keys sit under its title, the way pi's `TreeHelp`
        // prints them, instead of in a footer.
        assert_eq!(row_text(&rows[1]), "  Session Tree");
        let help = row_text(&rows[2]);
        for hint in [
            "type to search",
            "Up/Down move",
            "Shift+L label",
            "Enter open",
            "Esc cancel",
        ] {
            assert!(
                help.contains(hint),
                "the tree help {help:?} carries {hint:?}"
            );
        }
        assert!(
            row_text(&rows[3]).starts_with("> "),
            "the tree prints its query line under the help: {:?}",
            row_text(&rows[3])
        );
        let first = tree_first_item_index(&rows);
        assert!(
            row_text(&rows[first]).starts_with("› "),
            "the tree paints the thread cursor: {:?}",
            row_text(&rows[first])
        );

        let fork = app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                session_id: SessionId::new(),
                kind: BranchPickerKind::Fork,
                items: fork_items(3),
                selected: 1,
                tree: None,
            });
        });
        let rows = branch_picker(&fork, 240);
        assert_panel_hint("fork", &rows, &["↑↓ select", "Enter open", "Esc cancel"]);
        assert_eq!(
            row_text(&rows[6]),
            "› turn 1",
            "the fork list paints the selected message with pi's cursor"
        );

        let settings = app_with(|app| {
            app.settings_picker = Some(SettingsPicker {
                items: vec![SettingsRow::Theme, SettingsRow::AutoCompaction],
                selected: 0,
            });
        });
        let rows = settings_picker(&settings, 240);
        assert_panel_hint(
            "settings",
            &rows,
            &["Enter/Space to change", "Esc to cancel"],
        );
        assert!(
            row_text(&rows[2]).starts_with("→ "),
            "the settings list keeps the select cursor: {:?}",
            row_text(&rows[2])
        );

        let model = app_with(|app| {
            app.scoped_models = scoped_models(&["test-provider/model-0"]);
            app.model_picker =
                Some(app.model_picker_with(model_items(3), LineEditor::default(), 0));
        });
        let rows = model_picker(&model, 240);
        assert_panel_hint(
            "model",
            &rows,
            &[
                "type filter",
                "Up/Down select",
                "Tab scope",
                "Enter switch",
                "Ctrl+S default",
                "Esc cancel",
            ],
        );
        assert!(
            row_text(&rows[4]).starts_with("→ "),
            "the model list keeps the select cursor: {:?}",
            row_text(&rows[4])
        );

        let scoped = app_with(|app| {
            app.scoped_models_editor = Some(ScopedModelsEditor {
                items: scoped_items(3),
                selected: 0,
                enabled_ids: None,
                dirty: false,
            });
        });
        let rows = scoped_models_editor(&scoped, 240);
        assert_panel_hint(
            "scoped models",
            &rows,
            &[
                "Enter toggle",
                "Ctrl+A all",
                "Ctrl+X clear",
                "Ctrl+P provider",
                "Alt+Up/Alt+Down reorder",
                "Ctrl+S save",
                "Esc close",
            ],
        );
        assert!(
            row_text(&rows[3]).starts_with("→ "),
            "the scoped-models list keeps the select cursor: {:?}",
            row_text(&rows[3])
        );

        for (label, panel) in [
            ("thinking", super::thinking_picker(&thinking, 20)),
            ("theme", theme_picker(&theme, 20)),
            ("session", session_picker(&session, 20)),
            ("tree", branch_picker(&tree, 20)),
            ("fork", branch_picker(&fork, 20)),
            ("settings", settings_picker(&settings, 20)),
            ("model", model_picker(&model, 20)),
            ("scoped models", scoped_models_editor(&scoped, 20)),
        ] {
            let footer = panel
                .get(panel.len() - 2)
                .expect("a panel paints a footer row before its trailing blank row");
            assert!(
                text::line_width(footer) <= 20,
                "{label}: a narrow terminal clips the footer instead of wrapping it"
            );
        }
    }

    #[test]
    fn trust_picker_renders_partial_decisions_plugin_rows_and_options() {
        init_test_theme();
        let app = app_with(|app| {
            app.trust_picker = Some(trust_picker_state(
                &[("alpha", "sha256:alpha"), ("beta", "sha256:beta")],
                &[("alpha", "sha256:alpha")],
            ));
        });
        let rows = trust_picker(&app, 120);

        assert_eq!(row_text(&rows[1]), "Project trust");
        assert_eq!(rows[1].spans[0].style.fg, theme::fg("accent").fg);
        assert!(rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(row_text(&rows[2]), "/work/vanora");
        assert_eq!(rows[2].spans[0].style.fg, theme::fg("muted").fg);
        assert_eq!(row_text(&rows[4]), "Saved decision: partial (/work/vanora)");
        assert_eq!(row_text(&rows[5]), "Current session: untrusted");
        assert_eq!(row_text(&rows[6]), "Changes apply to future sessions.");
        assert_eq!(row_text(&rows[8]), "  ✓ alpha");
        assert_eq!(rows[8].spans[1].style.fg, theme::fg("accent").fg);
        assert_eq!(row_text(&rows[9]), "  beta");
        assert_eq!(rows[9].spans[1].style.fg, theme::fg("muted").fg);
        assert_eq!(row_text(&rows[11]), "→ Trust project plugins");
        assert_eq!(rows[11].spans[0].style.fg, theme::fg("accent").fg);
        assert_eq!(row_text(&rows[12]), "  Don't trust project plugins");
        assert_eq!(row_text(&rows[14]), "  ↑↓ select · Enter save · Esc cancel");
    }

    #[test]
    fn trust_picker_marks_a_fully_trusted_project_and_its_saved_option() {
        init_test_theme();
        let app = app_with(|app| {
            app.trust_picker = Some(trust_picker_state(
                &[("alpha", "sha256:alpha")],
                &[("alpha", "sha256:alpha")],
            ));
        });
        let rows = trust_picker(&app, 120);

        assert_eq!(row_text(&rows[4]), "Saved decision: trusted (/work/vanora)");
        assert_eq!(row_text(&rows[5]), "Current session: trusted");
        assert_eq!(row_text(&rows[8]), "  ✓ alpha");
        assert_eq!(row_text(&rows[10]), "→ ✓ Trust project plugins");
        assert_eq!(row_text(&rows[11]), "  Don't trust project plugins");
    }

    #[test]
    fn fork_picker_renders_pi_title_description_and_two_line_messages() {
        init_test_theme();
        let app = app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                session_id: SessionId::new(),
                kind: BranchPickerKind::Fork,
                items: fork_items(3),
                selected: 1,
                tree: None,
            });
        });
        let rows = branch_picker(&app, 240);

        assert_eq!(row_text(&rows[1]), "Fork from Message");
        assert_eq!(rows[1].spans[0].style.fg, theme::fg("accent").fg);
        assert!(rows[1].spans[0].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(
            row_text(&rows[2]),
            "Select a user message to copy the active path up to that point into a new session"
        );
        assert_eq!(rows[2].spans[0].style.fg, theme::fg("muted").fg);
        assert!(
            !rows
                .iter()
                .any(|row| row_text(row).contains("Fork session")),
            "the fork picker no longer paints the generic branch header"
        );

        assert_eq!(row_text(&rows[3]), "  turn 0");
        assert_eq!(row_text(&rows[4]), "  Message 1 of 3");
        assert_eq!(row_text(&rows[6]), "› turn 1");
        assert_eq!(row_text(&rows[7]), "  Message 2 of 3");
        assert_eq!(row_text(&rows[9]), "  turn 2");
        assert_eq!(row_text(&rows[10]), "  Message 3 of 3");
        for blank in [5, 8] {
            assert_eq!(
                text::line_width(&rows[blank]),
                0,
                "entries are separated by a blank row"
            );
        }
        assert_eq!(rows[6].spans[0].content.as_ref(), "› ");
        assert_eq!(rows[6].spans[0].style.fg, theme::fg("accent").fg);
        assert!(rows[6].spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert!(!rows[3].spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(
            row_text(&rows[12]),
            "  ↑↓ select · Enter open · Esc cancel",
            "the footer carries pi's keys under the list"
        );
    }

    #[test]
    fn fork_picker_windows_messages_and_clips_them_to_the_width() {
        init_test_theme();
        let app = app_with(|app| {
            let mut items = fork_items(13);
            if let BranchPickerRow::Fork(message) = &mut items[12].row {
                *message = "x".repeat(200);
            }
            app.branch_picker = Some(BranchPicker {
                session_id: SessionId::new(),
                kind: BranchPickerKind::Fork,
                items,
                selected: 12,
                tree: None,
            });
        });
        let rows = branch_picker(&app, 40);

        assert_eq!(
            row_text(&rows[3]),
            "  turn 3",
            "the window starts at the selected message"
        );
        let selected = rows
            .iter()
            .position(|row| row_text(row).starts_with("› "))
            .expect("the fork list paints its selected message");
        assert!(row_text(&rows[selected]).starts_with("› xxx"));
        assert_eq!(
            text::line_width(&rows[selected]),
            40,
            "a long message is clipped to the terminal width"
        );
        assert!(
            rows.iter().any(|row| row_text(row) == "  (13/13)"),
            "the window counter follows the messages"
        );
        assert!(
            rows.iter()
                .any(|row| row_text(row) == "  ↑↓ select · Enter open · Esc cancel"),
            "the footer stays after the counter"
        );
    }

    #[test]
    fn fork_picker_empty_state_names_no_user_messages() {
        init_test_theme();
        let app = app_with(|app| {
            app.branch_picker = Some(BranchPicker {
                session_id: SessionId::new(),
                kind: BranchPickerKind::Fork,
                items: Vec::new(),
                selected: 0,
                tree: None,
            });
        });
        let rows = branch_picker(&app, 240);

        assert_eq!(row_text(&rows[1]), "Fork from Message");
        assert_eq!(row_text(&rows[3]), "  No user messages found");
        assert_eq!(rows[3].spans[0].style.fg, theme::fg("muted").fg);
        assert_panel_hint(
            "fork empty",
            &rows,
            &["↑↓ select", "Enter open", "Esc cancel"],
        );
    }

    fn row_text(line: &Line<'_>) -> String {
        line.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect()
    }

    /// The ANSI form of one session-picker row, built from the runs the line builder paints.
    fn legacy_row(runs: &[RowRun]) -> String {
        runs.iter()
            .map(|run| {
                let styled = theme::styled(run.foreground, run.background, &run.text);
                let styled = if run.bold {
                    format!("\x1b[1m{styled}\x1b[22m")
                } else {
                    styled
                };
                if run.reversed {
                    format!("\x1b[7m{styled}\x1b[27m")
                } else {
                    styled
                }
            })
            .collect()
    }

    /// The ANSI form of one select-list row, built from the content the line builder paints.
    fn legacy_select_row(
        cursor: &str,
        label: &str,
        description: &str,
        selected: bool,
        width: u16,
    ) -> String {
        let content = select_row_content(cursor, label, description, selected, width);
        if selected {
            let padding = usize::from(width.max(1)).saturating_sub(display_width(&content));
            theme::styled(
                Some("text"),
                Some("selectedBg"),
                &format!("{content}{}", " ".repeat(padding)),
            )
        } else {
            theme::foreground("muted", &content)
        }
    }

    /// The ANSI form of one settings row, built from the content the line builder paints.
    fn legacy_settings_row(
        label: &str,
        value: &str,
        label_width: usize,
        selected: bool,
        width: u16,
    ) -> String {
        let content = settings_row_content(label, value, label_width, selected, width);
        if selected {
            theme::foreground("accent", &content)
        } else {
            theme::foreground("muted", &content)
        }
    }

    /// The ANSI form of one picker footer hint row, built from the content the line builder
    /// paints.
    fn legacy_hint_row(app: &App, width: u16, hints: &[PickerHint]) -> String {
        theme::foreground(
            "muted",
            &format!(
                "{}\n",
                text::clip_text(&hint_content(app, hints), usize::from(width.max(1)))
            ),
        )
    }

    /// The ANSI form of the fork list's footer hint row.
    fn legacy_fork_hint_row(app: &App, width: u16) -> String {
        theme::foreground(
            "muted",
            &format!(
                "{}\n",
                text::clip_text(&fork_hint_content(app), usize::from(width.max(1)))
            ),
        )
    }

    fn legacy_model_picker_scope_row(scope: ModelScope) -> String {
        let active = |text: &str| theme::foreground("accent", text);
        let inactive = |text: &str| theme::foreground("muted", text);
        let all = if scope == ModelScope::All {
            active("all")
        } else {
            inactive("all")
        };
        let scoped = if scope == ModelScope::Scoped {
            active("scoped")
        } else {
            inactive("scoped")
        };
        format!(
            "{}{}{}{}",
            theme::foreground("muted", "Scope: "),
            all,
            theme::foreground("muted", " | "),
            scoped
        )
    }

    fn legacy_model_picker_row(
        app: &App,
        item: &crate::PromptAutocompleteItem,
        selected: bool,
        width: u16,
    ) -> String {
        let content = model_picker_row_content(app, item, selected, width);
        if selected {
            let padding = usize::from(width.max(1)).saturating_sub(display_width(&content));
            theme::styled(
                Some("text"),
                Some("selectedBg"),
                &format!("{content}{}", " ".repeat(padding)),
            )
        } else {
            theme::foreground("muted", &content)
        }
    }

    /// The ANSI overlay string the row builders replaced, frozen as the oracle's expectation.
    ///
    /// Copied verbatim from `draw` before the conversion: it concatenates the same blocks, in the
    /// same order, into one string.
    fn legacy_transcript_overlay(app: &App, width: u16) -> String {
        let mut overlay = String::new();
        if app.access_panel.is_none() && app.durable_panel.is_none() {
            for call in app.streaming_tool_calls.values() {
                if app.show_streaming_tool_details {
                    let arguments = streaming_arguments_preview(&call.arguments);
                    overlay.push_str(&format!(
                        "\n{}\n{}\n",
                        theme::styled(
                            Some("toolTitle"),
                            Some("toolPendingBg"),
                            &format!(
                                "[preparing tool] {} · Hide details ({})",
                                sanitize_terminal_text(&call.name),
                                app.keymap.current().display_keys(keymap::TOOLS_EXPAND)
                            )
                        ),
                        theme::styled(
                            Some("toolOutput"),
                            Some("toolPendingBg"),
                            &sanitize_terminal_text(&arguments)
                        )
                    ));
                } else {
                    overlay.push_str(&format!(
                        "\n{}\n",
                        theme::styled(
                            Some("toolTitle"),
                            Some("toolPendingBg"),
                            &format!(
                                "[preparing tool] {} · Show details ({})",
                                sanitize_terminal_text(&call.name),
                                app.keymap.current().display_keys(keymap::TOOLS_EXPAND)
                            )
                        )
                    ));
                }
            }
        }
        if app.access_panel.is_none()
            && app.durable_panel.is_none()
            && let Some(request) = app.current_interaction()
        {
            overlay.push_str("\n── Agent interaction ──\n");
            match request.kind() {
                InteractionKind::Question { question, choices } => {
                    overlay.push_str(&sanitize_terminal_text(question));
                    overlay.push('\n');
                    for (index, choice) in choices.iter().enumerate() {
                        let marker = if index == app.interaction_choice {
                            "›"
                        } else {
                            " "
                        };
                        overlay.push_str(&format!(
                            " {marker} {}. {}\n",
                            index + 1,
                            sanitize_terminal_text(choice)
                        ));
                    }
                    overlay.push_str(
                        "Type a custom answer · Shift+Enter for a new line · Enter to answer.\n",
                    );
                }
                InteractionKind::Permission { tool_name, input } => {
                    let input =
                        serde_json::to_string_pretty(&input).unwrap_or_else(|_| "{}".to_owned());
                    overlay.push_str(&format!(
                        "Allow tool {} with input:\n{}\n",
                        sanitize_terminal_text(tool_name),
                        sanitize_terminal_text(&input)
                    ));
                    for (index, choice) in
                        ["Allow once", "Allow session", "Deny"].iter().enumerate()
                    {
                        let marker = if index == app.interaction_choice {
                            "›"
                        } else {
                            " "
                        };
                        overlay.push_str(&format!(" {marker} {}\n", choice));
                    }
                    overlay.push_str("Press a/s/d or ↑/↓ and Enter.\n");
                }
                InteractionKind::PlanApproval { plan } => {
                    overlay.push_str(&sanitize_terminal_text(plan));
                    overlay.push('\n');
                    for (index, (_, label)) in crate::PLAN_APPROVAL_CHOICES.iter().enumerate() {
                        let marker = if index == app.interaction_choice {
                            "›"
                        } else {
                            " "
                        };
                        overlay.push_str(&format!(" {marker} {}. {label}\n", index + 1));
                    }
                    overlay.push_str("Press 1-4 or ↑/↓ and Enter.\n");
                }
            }
        }
        if let Some(picker) = &app.thinking_picker {
            overlay.push_str(&theme::foreground("accent", "\n── Thinking level ──\n"));
            let current = match app.thinking_selection {
                ThinkingSelection::Unspecified => None,
                selection => Some(thinking_selection_label(selection)),
            };
            for (index, item) in picker.items.iter().enumerate() {
                let description = thinking_level_description(&item.value);
                let description = if current == Some(item.value.as_str()) {
                    if description.is_empty() {
                        "current".to_owned()
                    } else {
                        format!("{description} · current")
                    }
                } else {
                    description.to_owned()
                };
                overlay.push_str(&legacy_select_row(
                    SELECT_CURSOR,
                    &item.value,
                    &description,
                    index == picker.selected,
                    width,
                ));
                overlay.push('\n');
            }
            overlay.push_str(&legacy_hint_row(app, width, &thinking_picker_hints()));
        }
        if let Some(picker) = &app.theme_picker {
            overlay.push_str(&theme::foreground("accent", "\n── Theme ──\n"));
            for (index, setting) in picker.items.iter().enumerate() {
                let described = theme::describe_setting(setting);
                let description = if setting == &theme::active_setting() {
                    format!("saved · {described}")
                } else {
                    described
                };
                overlay.push_str(&legacy_select_row(
                    SELECT_CURSOR,
                    setting,
                    &description,
                    index == picker.selected,
                    width,
                ));
                overlay.push('\n');
            }
            overlay.push_str(&legacy_hint_row(app, width, &theme_picker_hints()));
        }
        if let Some(picker) = &app.session_picker {
            overlay.push('\n');
            overlay.push_str(&legacy_row(&session_picker_header_runs(picker, width)));
            overlay.push('\n');
            for runs in session_picker_hint_runs(app, picker, width) {
                overlay.push_str(&legacy_row(&runs));
                overlay.push('\n');
            }
            overlay.push_str(&legacy_row(&query_row_runs(&picker.query, width, true)));
            overlay.push('\n');
            if let Some(rename) = &picker.rename {
                let cursor = rename.cursor.min(rename.name.graphemes(true).count());
                let (before, after) = rename
                    .name
                    .grapheme_indices(true)
                    .nth(cursor)
                    .map_or((rename.name.as_str(), ""), |(byte, _)| {
                        (&rename.name[..byte], &rename.name[byte..])
                    });
                overlay.push_str(&theme::foreground(
                    "muted",
                    "  Rename session · Enter save · Esc cancel · Ctrl+U clear\n",
                ));
                overlay.push_str(&format!(
                    "  {}{}{}\n",
                    sanitize_single_line(before),
                    theme::foreground("accent", "▏"),
                    sanitize_single_line(after)
                ));
            }
            let filtered = filtered_session_picker_items(
                &picker.items,
                &picker.query,
                picker.scope,
                picker.current_dir.as_deref(),
                picker.sort,
                picker.named_only,
            );
            if filtered.is_empty() {
                overlay.push_str(&legacy_row(&session_picker_empty_runs(app, picker, width)));
                overlay.push('\n');
            }
            let now_ms = unix_now_ms();
            const VISIBLE_PICKER_ITEMS: usize = 10;
            let start = picker
                .selected
                .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
                .min(filtered.len().saturating_sub(VISIBLE_PICKER_ITEMS));
            for (index, item) in filtered
                .iter()
                .enumerate()
                .skip(start)
                .take(VISIBLE_PICKER_ITEMS)
            {
                overlay.push_str(&legacy_row(&session_picker_row_runs(
                    picker,
                    item,
                    index == picker.selected,
                    now_ms,
                    width,
                )));
                overlay.push('\n');
            }
            if filtered.len() > VISIBLE_PICKER_ITEMS {
                overlay.push_str(&legacy_row(&session_picker_counter_runs(
                    picker.selected,
                    filtered.len(),
                )));
                overlay.push('\n');
            }
        }
        if let Some(picker) = &app.branch_picker {
            if matches!(picker.kind, BranchPickerKind::Fork) {
                overlay.push('\n');
                overlay.push_str(&legacy_row(&fork_title_runs()));
                overlay.push('\n');
                overlay.push_str(&theme::foreground(
                    "muted",
                    &format!(
                        "{}\n",
                        text::clip_text(FORK_DESCRIPTION, usize::from(width.max(1)))
                    ),
                ));
                if picker.items.is_empty() {
                    overlay.push_str(&theme::foreground("muted", "  No user messages found\n"));
                } else {
                    const VISIBLE_PICKER_ITEMS: usize = 10;
                    let start = picker
                        .selected
                        .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
                        .min(picker.items.len().saturating_sub(VISIBLE_PICKER_ITEMS));
                    let end = (start + VISIBLE_PICKER_ITEMS).min(picker.items.len());
                    for (index, item) in picker
                        .items
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(VISIBLE_PICKER_ITEMS)
                    {
                        let message = match &item.row {
                            BranchPickerRow::Fork(message) => message.as_str(),
                            BranchPickerRow::Tree(_) => "",
                        };
                        overlay.push_str(&legacy_row(&fork_message_runs(
                            message,
                            index == picker.selected,
                            width,
                        )));
                        overlay.push('\n');
                        overlay.push_str(&theme::foreground(
                            "muted",
                            &format!("  Message {} of {}\n", index + 1, picker.items.len()),
                        ));
                        overlay.push('\n');
                    }
                    if start > 0 || end < picker.items.len() {
                        overlay.push_str(&theme::foreground(
                            "muted",
                            &format!("  ({}/{})\n", picker.selected + 1, picker.items.len()),
                        ));
                    }
                }
                overlay.push_str(&legacy_fork_hint_row(app, width));
            } else {
                overlay.push('\n');
                overlay.push_str(&legacy_row(&tree_title_runs()));
                overlay.push('\n');
                for runs in tree_help_runs(app, width) {
                    overlay.push_str(&legacy_row(&runs));
                    overlay.push('\n');
                }
                if let Some(tree) = picker.tree.as_ref() {
                    overlay.push_str(&legacy_row(&query_row_runs(
                        &tree.search_query,
                        width,
                        app.tree_label_edit.is_none(),
                    )));
                    overlay.push('\n');
                }
                if let Some(editor) = &app.tree_label_edit {
                    let cursor = editor.cursor.min(editor.text.graphemes(true).count());
                    let (before, after) = editor
                        .text
                        .grapheme_indices(true)
                        .nth(cursor)
                        .map_or((editor.text.as_str(), ""), |(byte, _)| {
                            (&editor.text[..byte], &editor.text[byte..])
                        });
                    overlay.push_str(&theme::foreground(
                        "muted",
                        "  Edit label · Enter save · empty clears · Esc cancel\n",
                    ));
                    overlay.push_str(&format!(
                        "  [{}{}{}]\n",
                        sanitize_single_line(before),
                        theme::foreground("accent", "▏"),
                        sanitize_single_line(after)
                    ));
                }
                if picker.items.is_empty() {
                    overlay.push_str(&theme::foreground("muted", "  No entries found\n"));
                    overlay.push_str(&theme::foreground(
                        "muted",
                        &format!("  (0/0){}\n", tree_status_labels(picker)),
                    ));
                } else {
                    const VISIBLE_PICKER_ITEMS: usize = 10;
                    let start = picker
                        .selected
                        .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
                        .min(picker.items.len().saturating_sub(VISIBLE_PICKER_ITEMS));
                    let window = picker
                        .items
                        .iter()
                        .enumerate()
                        .skip(start)
                        .take(VISIBLE_PICKER_ITEMS)
                        .filter_map(|(index, item)| match &item.row {
                            BranchPickerRow::Tree(tree) => {
                                Some(tree_viewport_row(tree, index == picker.selected))
                            }
                            BranchPickerRow::Fork(_) => None,
                        })
                        .collect::<Vec<_>>();
                    for runs in tree_viewport_runs(&window, width) {
                        overlay.push_str(&legacy_row(&runs));
                        overlay.push('\n');
                    }
                    overlay.push_str(&theme::foreground(
                        "muted",
                        &format!(
                            "  ({}/{}){}\n",
                            picker.selected + 1,
                            picker.items.len(),
                            tree_status_labels(picker)
                        ),
                    ));
                }
            }
        }
        if let Some(picker) = &app.settings_picker
            && app.model_picker.is_none()
            && app.theme_picker.is_none()
            && app.thinking_picker.is_none()
        {
            overlay.push_str(&theme::foreground("accent", "\n── Settings ──\n"));
            let label_width = settings_label_width(picker.items.iter().map(|row| row.label()));
            const VISIBLE_PICKER_ITEMS: usize = 10;
            let start = picker
                .selected
                .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
                .min(picker.items.len().saturating_sub(VISIBLE_PICKER_ITEMS));
            for (index, row) in picker
                .items
                .iter()
                .enumerate()
                .skip(start)
                .take(VISIBLE_PICKER_ITEMS)
            {
                overlay.push_str(&legacy_settings_row(
                    row.label(),
                    &settings_row_value(app, *row),
                    label_width,
                    index == picker.selected,
                    width,
                ));
                overlay.push('\n');
            }
            if picker.items.len() > VISIBLE_PICKER_ITEMS {
                overlay.push_str(&theme::foreground(
                    "dim",
                    &format!("  ({}/{})", picker.selected + 1, picker.items.len()),
                ));
                overlay.push('\n');
            }
            if let Some(row) = picker.items.get(picker.selected) {
                overlay.push('\n');
                for line in settings_description_lines(row.description(), width) {
                    overlay.push_str(&theme::foreground("dim", &format!("{line}\n")));
                }
            }
            overlay.push('\n');
            overlay.push_str(&theme::foreground(
                "dim",
                &format!(
                    "{}\n",
                    text::clip_text(&settings_hint_content(app), usize::from(width.max(1)))
                ),
            ));
        }
        if let Some(picker) = &app.model_picker {
            overlay.push_str(&theme::foreground("accent", "\n── Select model ──\n"));
            if app.scoped_models.is_empty() {
                overlay.push_str(&theme::foreground(
                    "warning",
                    &format!("{MODEL_PICKER_NO_SCOPE_WARNING}\n"),
                ));
            } else {
                overlay.push_str(&legacy_model_picker_scope_row(app.model_picker_scope));
                overlay.push('\n');
            }
            overlay.push_str(&legacy_row(&query_row_runs(&picker.query, width, true)));
            overlay.push('\n');
            let filtered = filtered_model_picker_items(
                &picker.items,
                &picker.query,
                app.model_picker_scope,
                &app.scoped_models,
                app.current_model_value.as_deref(),
                app.default_model_value.as_deref(),
            );
            if filtered.is_empty() {
                overlay.push_str(&theme::foreground("muted", "  No matching models\n"));
            } else {
                const VISIBLE_PICKER_ITEMS: usize = 10;
                let start = picker
                    .selected
                    .saturating_sub(VISIBLE_PICKER_ITEMS / 2)
                    .min(filtered.len().saturating_sub(VISIBLE_PICKER_ITEMS));
                for (index, item) in filtered
                    .iter()
                    .enumerate()
                    .skip(start)
                    .take(VISIBLE_PICKER_ITEMS)
                {
                    overlay.push_str(&legacy_model_picker_row(
                        app,
                        item,
                        index == picker.selected,
                        width,
                    ));
                    overlay.push('\n');
                }
                if filtered.len() > VISIBLE_PICKER_ITEMS {
                    overlay.push_str(&theme::foreground(
                        "muted",
                        &format!("  ({}/{})", picker.selected + 1, filtered.len()),
                    ));
                    overlay.push('\n');
                }
                overlay.push_str(&theme::foreground(
                    "muted",
                    &format!(
                        "  Model Name: {}\n",
                        model_picker_display_name(filtered[picker.selected])
                    ),
                ));
            }
            match model_picker_refresh_status(app) {
                Some(ModelPickerRefreshStatus::Refreshing) => {
                    overlay.push_str(&theme::foreground(
                        "muted",
                        "  Refreshing model catalogs…\n",
                    ));
                }
                Some(ModelPickerRefreshStatus::Failed(status)) => {
                    overlay.push_str(&theme::foreground(
                        "error",
                        &format!("{}\n", sanitize_single_line(status)),
                    ));
                }
                None => {}
            }
            overlay.push_str(&legacy_hint_row(app, width, &model_picker_hints(app)));
        }
        if let Some(editor) = &app.scoped_models_editor {
            overlay.push_str(&theme::foreground("accent", "\n── Model scope ──\n"));
            overlay.push_str(&theme::foreground(
                "muted",
                &format!("{}\n", scoped_models_subtitle(app)),
            ));
            const VISIBLE_MODELS: usize = 10;
            let start = editor
                .selected
                .saturating_sub(VISIBLE_MODELS / 2)
                .min(editor.items.len().saturating_sub(VISIBLE_MODELS));
            for (index, item) in editor
                .items
                .iter()
                .enumerate()
                .skip(start)
                .take(VISIBLE_MODELS)
            {
                let checked =
                    if scoped_selection_is_enabled(editor.enabled_ids.as_deref(), &item.key) {
                        "✓"
                    } else {
                        " "
                    };
                let label = format!("{checked} {}", item.model_id);
                let mut parts = Vec::new();
                if !item.name.is_empty() && item.name != item.model_id {
                    parts.push(sanitize_single_line(&item.name));
                }
                parts.push(format!("[{}]", item.provider));
                if item.current {
                    parts.push("current".to_owned());
                }
                let description = parts.join(" · ");
                overlay.push_str(&legacy_select_row(
                    SELECT_CURSOR,
                    &label,
                    &description,
                    index == editor.selected,
                    width,
                ));
                overlay.push('\n');
            }
            if editor.items.len() > VISIBLE_MODELS {
                overlay.push_str(&theme::foreground(
                    "muted",
                    &format!("  ({}/{})\n", editor.selected + 1, editor.items.len()),
                ));
            }
            overlay.push_str(&theme::foreground(
                "muted",
                &format!(
                    "  {}\n",
                    scoped_selection_label(editor.enabled_ids.as_deref(), editor.items.len())
                ),
            ));
            overlay.push_str(&legacy_hint_row(app, width, &scoped_models_hints()));
        }
        if let Some(panel) = login::render_panel(app) {
            overlay.push_str(&text::to_ansi(&panel));
        }
        overlay
    }
}
