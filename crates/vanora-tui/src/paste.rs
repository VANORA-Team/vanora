//! Text input routing shared by terminal paste and the system clipboard.

use super::*;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum BracketedPasteTarget {
    Login,
    Project,
    ImSetup,
    TreeLabelEdit(EntryId),
    BranchSummary(EntryId),
    GoalEditor,
    Mcp(u64, mcp_picker::TextField),
    ModelPicker,
    SettingsQuery,
    ScopedModels,
    SessionQuery(u64),
    SessionRename(u64, SessionId),
    TreeSearch,
    Search,
    HistorySearch,
    WorkspaceFilter,
    WorkspacePath,
    PluginPackage,
    PluginInput(vanora_tui_sdk::ComponentAddress),
    HostPath,
    HostInvitation,
    HostAdvanced(usize),
    HostTaskDirectory,
    Prompt,
    Interaction,
    Ignored,
}

pub(crate) fn bracketed_paste_target(app: &App) -> BracketedPasteTarget {
    use BracketedPasteTarget as Target;

    if let Some(trust_prompt::WorkspaceTrustPrompt::Manage(manager)) = &app.local_workspace_trust {
        return manager.paste_target();
    }
    if trust_prompt::workspace_dialog_open(app) {
        return Target::Ignored;
    }
    if history_search::visible(app).is_some() {
        return Target::HistorySearch;
    }
    if let Some(panel) = &app.plugin_panel {
        return panel
            .package_input()
            .map_or(Target::Ignored, |_| Target::PluginPackage);
    }
    if tui_plugins::is_open(app) {
        return tui_plugins::with_clipboard_input(app, |address, _| Target::PluginInput(address))
            .unwrap_or(Target::Ignored);
    }
    if app.host_tasks.is_open() {
        return host_tasks::clipboard_directory(app)
            .map_or(Target::Ignored, |_| Target::HostTaskDirectory);
    }
    if let Some(picker) = &app.host_picker {
        return match picker {
            hosts::HostPicker::WorkspacePath { .. } => Target::HostPath,
            hosts::HostPicker::Invitation { .. } => Target::HostInvitation,
            hosts::HostPicker::Advanced(form) if form.input().is_some() => {
                Target::HostAdvanced(form.selected)
            }
            _ => Target::Ignored,
        };
    }
    if app.goal_editor.is_some() {
        return if app.goal_edit_request.is_none() {
            Target::GoalEditor
        } else {
            Target::Ignored
        };
    }
    if app.loading_goal_objective.is_some() || app.goal_creation_request.is_some() {
        return BracketedPasteTarget::Ignored;
    }
    // Active top-most modals take paste before an underlying transcript search so secrets pasted
    // into `/login` or `/im` never leak into a visible search bar.
    if app.login.is_some() {
        return BracketedPasteTarget::Login;
    }
    if app.im_setup.is_some() {
        return BracketedPasteTarget::ImSetup;
    }
    if let Some(editor) = &app.tree_label_edit {
        return Target::TreeLabelEdit(editor.target);
    }
    if let Some(editor) = &app.branch_summary_editor {
        return Target::BranchSummary(editor.target);
    }
    if app.mcp_picker.is_some() {
        return mcp_picker::clipboard_field(app)
            .map_or(Target::Ignored, |(id, field, _)| Target::Mcp(id, field));
    }
    if app.project_picker.is_some() {
        return Target::Project;
    }
    if let Some(picker) = &app.model_picker {
        return if picker.speed.is_none() {
            Target::ModelPicker
        } else {
            Target::Ignored
        };
    }
    if app.scoped_models_editor.is_some() {
        return BracketedPasteTarget::ScopedModels;
    }
    if let Some(picker) = &app.session_picker {
        return match &picker.mode {
            SessionPickerMode::Browse => Target::SessionQuery(picker.mount_id),
            SessionPickerMode::Rename(rename) => {
                Target::SessionRename(picker.mount_id, rename.session_id)
            }
            SessionPickerMode::ConfirmDelete(_) => Target::Ignored,
        };
    }
    if app
        .branch_picker
        .as_ref()
        .is_some_and(|picker| matches!(picker.kind, BranchPickerKind::Tree))
        && app.branch_summary_picker.is_none()
    {
        return BracketedPasteTarget::TreeSearch;
    }
    if app.access_panel.is_some()
        || app.role_model_picker.is_some()
        || app.theme_picker.is_some()
        || app.permission_preset_picker.is_some()
        || app.thinking_picker.is_some()
        || app.model_thinking_picker.is_some()
        || app.frame_margins_draft.is_some()
        || app.compaction_threshold_draft.is_some()
        || app.warnings_picker.is_some()
        || app.trust_picker.is_some()
        || app.local_workspace_trust.is_some()
        || app.side_question_picker.is_some()
        || app.goal_editor.is_some()
        || app.goal_confirmation.is_some()
        || app.compact_confirm.is_some()
        || app.bug_report_prompt.is_some()
        || app.branch_picker.is_some()
        || app.checkpoint_picker.is_some()
        || app.checkpoint_dialog.is_some()
        || app.branch_summary_picker.is_some()
        || app.durable_panel.is_some()
        || app.tool_detail_focus.is_some()
    {
        return BracketedPasteTarget::Ignored;
    }
    if app.settings_picker.is_some() {
        return Target::SettingsQuery;
    }
    if current_question_key(app).is_some() {
        return BracketedPasteTarget::Interaction;
    }
    if app.state == RunState::AwaitingInteraction {
        return BracketedPasteTarget::Ignored;
    }
    if search_owns_input(app) {
        return BracketedPasteTarget::Search;
    }
    if app.show_team || app.show_todos || app.show_info_page {
        return BracketedPasteTarget::Ignored;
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
        BracketedPasteTarget::GoalEditor => {
            if let Some(editor) = &mut app.goal_editor {
                editor.text.insert(&normalize_bracketed_paste(text));
            }
            false
        }
        BracketedPasteTarget::Login => {
            login::handle_paste(app, text);
            false
        }
        BracketedPasteTarget::ImSetup => {
            im_setup::handle_paste(app, text);
            false
        }
        BracketedPasteTarget::TreeLabelEdit(_) => {
            let pasted = single_line_paste(text);
            if let Some(editor) = app.tree_label_edit.as_mut() {
                insert_grapheme_str(&mut editor.text, &mut editor.cursor, &pasted);
            }
            false
        }
        BracketedPasteTarget::BranchSummary(_) => {
            let pasted = single_line_paste(text);
            if let Some(editor) = app.branch_summary_editor.as_mut() {
                insert_grapheme_str(&mut editor.text, &mut editor.cursor, &pasted);
            }
            false
        }
        BracketedPasteTarget::Mcp(..) => {
            mcp_picker::paste(app, &single_line_paste(text));
            false
        }
        BracketedPasteTarget::Project => {
            project_picker::paste(app, &single_line_paste(text));
            false
        }
        BracketedPasteTarget::ModelPicker => {
            let pasted = single_line_paste(text);
            if !pasted.is_empty()
                && let Some(picker) = app.model_picker.as_mut()
            {
                picker.edit_query(
                    app.model_picker_scope,
                    &app.scoped_models,
                    app.current_model_value.as_deref(),
                    app.default_model_value.as_deref(),
                    |query| {
                        query.insert(&pasted);
                        true
                    },
                );
            }
            false
        }
        BracketedPasteTarget::SettingsQuery => {
            let pasted = single_line_paste(text);
            if !pasted.is_empty()
                && let Some(picker) = app.settings_picker.as_mut()
            {
                picker.edit_query(|query| {
                    query.insert(&pasted);
                    true
                });
            }
            false
        }
        BracketedPasteTarget::ScopedModels => {
            let pasted = single_line_paste(text);
            app.scoped_models_query.insert(&pasted);
            clamp_scoped_models_selection(app);
            false
        }
        BracketedPasteTarget::SessionQuery(_) | BracketedPasteTarget::SessionRename(..) => {
            let pasted = single_line_paste(text);
            if let Some(picker) = app.session_picker.as_mut() {
                match &mut picker.mode {
                    SessionPickerMode::Rename(rename) => rename.name.insert(&pasted),
                    SessionPickerMode::Browse if !pasted.is_empty() => picker.edit_query(|query| {
                        query.insert(&pasted);
                        true
                    }),
                    _ => {}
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
        BracketedPasteTarget::WorkspaceFilter | BracketedPasteTarget::WorkspacePath => {
            if let Some(trust_prompt::WorkspaceTrustPrompt::Manage(manager)) =
                &mut app.local_workspace_trust
            {
                manager.paste(text);
            }
            false
        }
        BracketedPasteTarget::HistorySearch => {
            if let Some(browser) = &mut app.history_search {
                browser.paste(text);
            }
            false
        }
        BracketedPasteTarget::PluginPackage => {
            if let Some(panel) = &mut app.plugin_panel {
                panel.paste_package(text);
            }
            false
        }
        BracketedPasteTarget::PluginInput(_) => {
            tui_plugins::dispatch(app, &Event::Paste(text.to_owned()));
            false
        }
        BracketedPasteTarget::HostPath
        | BracketedPasteTarget::HostInvitation
        | BracketedPasteTarget::HostAdvanced(_) => {
            hosts::handle_picker_paste(app, text);
            false
        }
        BracketedPasteTarget::HostTaskDirectory => {
            host_tasks::handle_paste(app, text);
            false
        }
        BracketedPasteTarget::Prompt => {
            if attach_pasted_image_path(app, text).is_some() {
                return false;
            }
            app.insert_prompt_paste(text);
            true
        }
        BracketedPasteTarget::Interaction => {
            app.paste_question_answer(&normalize_bracketed_paste(text));
            false
        }
        BracketedPasteTarget::Ignored => false,
    }
}

/// Only visible, ordinary text fields offer a whole-field copy.
#[cfg(test)]
pub(crate) fn focused_clipboard_text(
    app: &App,
) -> Option<(&'static str, std::borrow::Cow<'_, str>)> {
    use BracketedPasteTarget as Target;

    let (subject, text): (_, &str) = match bracketed_paste_target(app) {
        Target::GoalEditor => ("goal objective", &app.goal_editor.as_ref()?.text),
        Target::TreeLabelEdit(_) => ("tree label", &app.tree_label_edit.as_ref()?.text),
        Target::BranchSummary(_) => (
            "summary instructions",
            &app.branch_summary_editor.as_ref()?.text,
        ),
        Target::Mcp(..) => {
            let (_, field, value) = mcp_picker::clipboard_field(app)?;
            (field.label(), value)
        }
        Target::ModelPicker => ("model search", &app.model_picker.as_ref()?.query),
        Target::SettingsQuery => ("settings search", &app.settings_picker.as_ref()?.query),
        Target::ScopedModels => ("model scope search", &app.scoped_models_query),
        Target::SessionQuery(_) | Target::SessionRename(..) => {
            let picker = app.session_picker.as_ref()?;
            match &picker.mode {
                SessionPickerMode::Rename(rename) => ("session name", &rename.name),
                SessionPickerMode::Browse => ("session search", &picker.query),
                SessionPickerMode::ConfirmDelete(_) => return None,
            }
        }
        Target::TreeSearch => (
            "tree search",
            &app.branch_picker.as_ref()?.tree.as_ref()?.search_query,
        ),
        Target::Search => ("transcript search", &app.search.as_ref()?.editor),
        Target::WorkspaceFilter | Target::WorkspacePath => {
            let trust_prompt::WorkspaceTrustPrompt::Manage(manager) =
                app.local_workspace_trust.as_ref()?;
            let (label, editor) = manager.field()?;
            (label, &editor.query)
        }
        Target::HistorySearch => ("history search", app.history_search.as_ref()?.query()),
        Target::PluginPackage => (
            "plugin package path or URL",
            app.plugin_panel.as_ref()?.package_input()?,
        ),
        Target::PluginInput(_) => {
            return tui_plugins::with_clipboard_input(app, |_, value| {
                ("plugin input", value.to_owned().into())
            });
        }
        Target::HostPath => {
            let hosts::HostPicker::WorkspacePath { input, .. } = app.host_picker.as_ref()? else {
                return None;
            };
            ("workspace path", input)
        }
        Target::HostAdvanced(_) => {
            let hosts::HostPicker::Advanced(form) = app.host_picker.as_ref()? else {
                return None;
            };
            form.input()?
        }
        Target::HostTaskDirectory => ("directory", host_tasks::clipboard_directory(app)?),
        Target::Interaction => ("answer text", &app.interaction_input),
        Target::Login => ("provider search", login::clipboard_query(app)?),
        Target::ImSetup
        | Target::HostInvitation
        | Target::Prompt
        | Target::Project
        | Target::Ignored => return None,
    };
    Some((subject, text.into()))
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> App {
        App::new("test-provider", None, "test-model", String::new(), None)
    }

    #[test]
    fn top_modals_take_bracketed_paste_before_open_search() {
        let mut app = test_app();
        app.search = Some(TranscriptSearch::new());
        login::open_test_auth_type_panel(&mut app);
        assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Login);
        assert!(!route_bracketed_paste(&mut app, "sk-secret-key"));
        assert!(
            app.search.as_ref().expect("search").query.is_empty(),
            "pasting into /login must never leak into an open search bar"
        );

        let directory = tempfile::tempdir().expect("tempdir");
        let mut app = test_app();
        app.search = Some(TranscriptSearch::new());
        im_setup::open_for_test(&mut app, directory.path().join("im.json"));
        assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::ImSetup);
        assert!(!route_bracketed_paste(&mut app, "bot-token"));
        assert!(app.search.as_ref().expect("search").query.is_empty());

        let mut app = test_app();
        app.search = Some(TranscriptSearch::new());
        let target = EntryId::new();
        app.tree_label_edit = Some(TreeLabelEditor {
            target,
            text: "pre".to_owned(),
            cursor: 3,
        });
        assert_eq!(
            bracketed_paste_target(&app),
            BracketedPasteTarget::TreeLabelEdit(target)
        );
        assert!(!route_bracketed_paste(&mut app, "e\u{0301}\r\nsuf"));
        assert!(app.search.as_ref().expect("search").query.is_empty());
        let editor = app.tree_label_edit.as_ref().expect("tree label edit");
        assert_eq!(editor.text, "pree\u{0301} suf");
        assert_eq!(editor.cursor, editor.text.graphemes(true).count());
    }

    #[test]
    fn modal_overlays_block_background_prompt_paste_bleedthrough() {
        let mut app = test_app();
        app.show_team = true;
        assert_eq!(bracketed_paste_target(&app), BracketedPasteTarget::Ignored);
        assert!(!route_bracketed_paste(&mut app, "leaked"));
        assert!(app.prompt.is_empty());

        let mut app = test_app();
        app.branch_summary_picker = Some(BranchSummaryPicker {
            target: EntryId::new(),
            selected: 0,
        });
        assert!(!route_bracketed_paste(&mut app, "leaked"));
        assert!(app.prompt.is_empty());

        let mut app = test_app();
        app.compact_confirm = Some(0);
        assert!(!route_bracketed_paste(&mut app, "leaked"));
        assert!(app.prompt.is_empty());
    }

    #[test]
    fn summary_editor_pastes_at_the_cursor_and_supplies_its_own_copy_text() {
        let mut app = test_app();
        app.set_prompt("background draft".to_owned());
        app.search = Some(TranscriptSearch::new());
        app.branch_summary_editor = Some(BranchSummaryEditor {
            target: EntryId::new(),
            text: "ab".to_owned(),
            cursor: 1,
        });
        let target = clipboard_paste_target(&app).unwrap();
        assert!(!apply_clipboard_paste(
            &mut app,
            target,
            ClipboardPayload::Text("中\r\n文".to_owned()),
        ));
        let editor = app
            .branch_summary_editor
            .as_ref()
            .expect("the summary editor stays open");
        assert_eq!(editor.text, "a中 文b");
        assert_eq!(editor.cursor, 4);
        assert!(app.search.as_ref().unwrap().query.is_empty());
        assert_eq!(app.prompt, "background draft");
    }
}
