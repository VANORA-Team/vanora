//! Bracketed-paste routing and normalisation.

use super::*;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BracketedPasteTarget {
    Login,
    ImSetup,
    Mcp,
    ModelPicker,
    ScopedModels,
    SessionPicker,
    TreeSearch,
    Search,
    Prompt,
    Interaction,
    Ignored,
}

pub(crate) fn bracketed_paste_target(app: &App) -> BracketedPasteTarget {
    if app.search.is_some() {
        return BracketedPasteTarget::Search;
    }
    if app.login.is_some() {
        return BracketedPasteTarget::Login;
    }
    if app.im_setup.is_some() {
        return BracketedPasteTarget::ImSetup;
    }
    if app.mcp_picker.is_some() {
        return BracketedPasteTarget::Mcp;
    }
    if app.model_picker.is_some() {
        return BracketedPasteTarget::ModelPicker;
    }
    if app.scoped_models_editor.is_some() {
        return BracketedPasteTarget::ScopedModels;
    }
    if app.session_picker.is_some() {
        return BracketedPasteTarget::SessionPicker;
    }
    if app
        .branch_picker
        .as_ref()
        .is_some_and(|picker| matches!(picker.kind, BranchPickerKind::Tree))
        && app.tree_label_edit.is_none()
    {
        return BracketedPasteTarget::TreeSearch;
    }
    if app.access_panel.is_some()
        || app.theme_picker.is_some()
        || app.permission_preset_picker.is_some()
        || app.thinking_picker.is_some()
        || app.settings_picker.is_some()
        || app.warnings_picker.is_some()
        || app.trust_picker.is_some()
        || app.branch_picker.is_some()
        || app.durable_panel.is_some()
        || app.tool_detail_focus.is_some()
        || app.show_todos
        || app.show_info_page
        || app.show_goal
    {
        return BracketedPasteTarget::Ignored;
    }
    if is_question_interaction(app) {
        return BracketedPasteTarget::Interaction;
    }
    if prompt_paste_target_available(app) {
        return BracketedPasteTarget::Prompt;
    }
    BracketedPasteTarget::Ignored
}

/// Route a bracketed paste without bypassing login, pickers, panels, or the
/// permission interaction. Returns whether prompt autocomplete should refresh.
pub(crate) fn route_bracketed_paste(app: &mut App, text: &str) -> bool {
    match bracketed_paste_target(app) {
        BracketedPasteTarget::Login => {
            login::handle_paste(app, text);
            false
        }
        BracketedPasteTarget::ImSetup => {
            im_setup::handle_paste(app, text);
            false
        }
        BracketedPasteTarget::Mcp => {
            mcp_picker::paste(app, &single_line_paste(text));
            false
        }
        BracketedPasteTarget::ModelPicker => {
            let pasted = single_line_paste(text);
            let mut picker = app.model_picker.take();
            if let Some(picker) = picker.as_mut() {
                picker.query.insert(&pasted);
                picker.refilter(
                    app.model_picker_scope,
                    &app.scoped_models,
                    app.current_model_value.as_deref(),
                    app.default_model_value.as_deref(),
                );
                picker.selected = 0;
            }
            app.model_picker = picker;
            false
        }
        BracketedPasteTarget::ScopedModels => {
            let pasted = single_line_paste(text);
            app.scoped_models_query.insert(&pasted);
            clamp_scoped_models_selection(app);
            false
        }
        BracketedPasteTarget::SessionPicker => {
            let pasted = single_line_paste(text);
            if let Some(picker) = app.session_picker.as_mut() {
                if let Some(rename) = picker.rename.as_mut() {
                    rename.name.insert(&pasted);
                } else {
                    picker.query.insert(&pasted);
                    picker.refilter();
                    picker.selected = 0;
                }
            }
            false
        }
        BracketedPasteTarget::TreeSearch => {
            let pasted = single_line_paste(text);
            if let Some(picker) = app.branch_picker.as_mut() {
                if let Some(tree) = picker.tree.as_mut() {
                    tree.search_query.insert(&pasted);
                    tree.folded.clear();
                }
                refresh_branch_picker_tree(picker);
            }
            false
        }
        BracketedPasteTarget::Search => {
            insert_transcript_search_paste(app, text);
            false
        }
        BracketedPasteTarget::Prompt => {
            app.insert_prompt_paste(text);
            true
        }
        BracketedPasteTarget::Interaction => {
            for character in normalize_bracketed_paste(text).chars() {
                app.insert_interaction_char(character);
            }
            false
        }
        BracketedPasteTarget::Ignored => false,
    }
}

/// Keeps the scoped-models selection on a row after the search query changed.
fn clamp_scoped_models_selection(app: &mut App) {
    let Some(editor) = app.scoped_models_editor.as_mut() else {
        return;
    };
    let filtered = filtered_scoped_models_indices(&editor.items, &app.scoped_models_query);
    editor.selected = editor.selected.min(filtered.len().saturating_sub(1));
}

/// A bracketed paste as the single line a query row can hold: its line breaks become spaces.
fn single_line_paste(text: &str) -> String {
    normalize_bracketed_paste(text).replace('\n', " ")
}

pub(crate) fn normalize_bracketed_paste(text: &str) -> String {
    let decoded = decode_tmux_csi_u_control_keys(text);
    let normalized = decoded
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .replace('\t', "    ");
    normalized
        .chars()
        .filter(|ch| *ch == '\n' || *ch as u32 >= 32)
        .collect()
}

fn decode_tmux_csi_u_control_keys(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut output = String::with_capacity(text.len());
    let mut index = 0;

    while index < bytes.len() {
        if bytes[index] == 0x1b && bytes.get(index + 1) == Some(&b'[') {
            let digits_start = index + 2;
            let mut digits_end = digits_start;
            while bytes.get(digits_end).is_some_and(u8::is_ascii_digit) {
                digits_end += 1;
            }
            if digits_end > digits_start
                && bytes.get(digits_end..digits_end + 3) == Some(&b";5u"[..])
                && let Ok(codepoint) = text[digits_start..digits_end].parse::<u32>()
                && ((97..=122).contains(&codepoint) || (65..=90).contains(&codepoint))
            {
                let control_code = if codepoint >= 97 {
                    codepoint - 96
                } else {
                    codepoint - 64
                };
                if let Some(ch) = char::from_u32(control_code) {
                    output.push(ch);
                    index = digits_end + 3;
                    continue;
                }
            }
        }

        let ch = text[index..]
            .chars()
            .next()
            .expect("index remains at a UTF-8 boundary");
        output.push(ch);
        index += ch.len_utf8();
    }

    output
}
