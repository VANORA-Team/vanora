//! The two-stage picker for user subagent model overrides.

use super::*;
use crate::runtime::{AgentScope, SubagentDefinition, SubagentModelSource, SubagentModels};
use crate::tui::slash_commands::CommandContext;

const INHERIT: &str = "inherit";
pub(crate) const VISIBLE_ROWS: usize = 8;

pub(crate) struct RoleModelPicker {
    settings_path: PathBuf,
    definitions: Vec<SubagentDefinition>,
    roles: ModelPicker,
    models: Option<ModelPicker>,
    user_models: SubagentModels,
    effective_models: SubagentModels,
}

impl RoleModelPicker {
    pub(crate) fn choices(&self) -> &ModelPicker {
        self.models.as_ref().unwrap_or(&self.roles)
    }

    pub(crate) fn choices_mut(&mut self) -> &mut ModelPicker {
        self.models.as_mut().unwrap_or(&mut self.roles)
    }

    pub(crate) fn role_for_model_list(&self) -> Option<&str> {
        self.models.as_ref()?;
        Some(&self.selected_role()?.id)
    }

    fn selected_role(&self) -> Option<&SubagentDefinition> {
        let index = *self.roles.filtered.get(self.roles.selected)?;
        self.definitions.get(index)
    }

    pub(crate) fn saved_model(&self, role: &str) -> &str {
        self.user_models
            .roles
            .get(role)
            .map_or(INHERIT, |entry| &entry.model)
    }

    pub(crate) fn role_model_label(&self, role: &str, parent: &str) -> String {
        let definition_model = self
            .definitions
            .iter()
            .find(|definition| definition.id == role)
            .and_then(|definition| definition.model.as_deref());
        let resolved = self
            .effective_models
            .resolve(role, definition_model, parent);
        let source = match resolved.source {
            SubagentModelSource::Parent => "inherited",
            source => source.label(),
        };
        sanitize_single_line(&format!("{} ({source})", resolved.model))
    }

    fn open_models(&mut self, catalog: &[PromptAutocompleteItem]) {
        let Some(role) = self.selected_role() else {
            return;
        };
        let saved = self.saved_model(&role.id);
        let mut items = vec![PromptAutocompleteItem {
            value: INHERIT.to_owned(),
            label: "Inherit".to_owned(),
            description: "Use the inherited model".to_owned(),
            is_directory: false,
        }];
        items.extend_from_slice(catalog);
        if saved != INHERIT && !catalog.iter().any(|item| item.value == saved) {
            items.push(PromptAutocompleteItem {
                value: saved.to_owned(),
                label: sanitize_single_line(saved),
                description: "Saved model · unavailable in the current catalog".to_owned(),
                is_directory: false,
            });
        }
        let mut models = ModelPicker::new(
            items,
            LineEditor::default(),
            0,
            ModelScope::All,
            &[],
            Some(saved),
            Some(INHERIT),
        );
        models.selected = models.filtered_position(saved).unwrap_or(0);
        self.models = Some(models);
    }

    fn save_selected_model(&mut self, model: Option<&str>) -> Result<String> {
        let role = self
            .role_for_model_list()
            .context("Select a role first")?
            .to_owned();
        crate::runtime::persist_subagent_role_model_at(&self.settings_path, &role, model)?;
        self.user_models.set_user_role_model(&role, model);
        self.effective_models.set_user_role_model(&role, model);
        self.models = None;
        Ok(role)
    }
}

pub(crate) fn handle_command(ctx: &mut CommandContext<'_>, prompt: &str, argument: &str) -> bool {
    let tab = &mut ctx.tabs[ctx.active_tab];
    let argument = argument.trim();
    let role = (!argument.is_empty()).then_some(argument);
    let result = if argument.split_whitespace().count() > 1 {
        Err(anyhow::anyhow!("Use /role-models or /role-models <role>"))
    } else {
        tab.local_resources
            .as_ref()
            .context("Session is unavailable")
            .and_then(|resources| open_picker(&mut tab.app, resources, role))
    };
    if let Err(error) = result {
        tab.app.status = sanitize_single_line(&format!("{error:#}"));
    }
    clear_submitted_command(&mut tab.app, prompt);
    true
}

fn open_picker(app: &mut App, resources: &LocalTabResources, role: Option<&str>) -> Result<()> {
    let user_config = resources
        .agent_user_dir
        .parent()
        .context("User settings directory is unavailable")?;
    let user_models = VanoraSettings::read_for_user(user_config).subagents;
    let (effective_models, scope) = if resources.workspace_trusted {
        (
            VanoraSettings::read_for_workspace(&resources.directory, user_config).subagents,
            AgentScope::Both,
        )
    } else {
        (user_models.clone(), AgentScope::User)
    };
    let definitions = crate::runtime::discover_agents(
        &resources.agent_user_dir,
        resources.directory.join(".vanora/agents"),
        scope,
    )?;
    let items = definitions
        .iter()
        .map(|definition| PromptAutocompleteItem {
            value: definition.id.clone(),
            label: definition.name.clone(),
            description: String::new(),
            is_directory: false,
        })
        .collect();
    let roles = ModelPicker::new(
        items,
        LineEditor::default(),
        0,
        ModelScope::All,
        &[],
        None,
        None,
    );
    let mut picker = RoleModelPicker {
        settings_path: user_config.join("settings.json"),
        definitions,
        roles,
        models: None,
        user_models,
        effective_models,
    };
    if let Some(role) = role {
        picker.roles.selected = picker
            .roles
            .filtered_position(role)
            .with_context(|| format!("Unknown subagent role {role:?}"))?;
        picker.open_models(&app.model_autocomplete_items);
    }
    app.role_model_picker = Some(picker);
    app.cancel_prompt_autocomplete();
    app.scroll_from_bottom = 0;
    app.status = "Subagent role models".to_owned();
    Ok(())
}

pub(crate) fn handle_key(app: &mut App, keymap: &keymap::Keymap, key: KeyEvent) -> Action {
    let Some(mut picker) = app.role_model_picker.take() else {
        return Action::None;
    };
    let choices = picker.choices_mut();
    let len = choices.filtered.len();
    let mut action = Action::None;
    match key.code {
        KeyCode::Up if len > 0 => choices.selected = (choices.selected + len - 1) % len,
        KeyCode::Down if len > 0 => choices.selected = (choices.selected + 1) % len,
        KeyCode::PageUp => choices.selected = choices.selected.saturating_sub(VISIBLE_ROWS),
        KeyCode::PageDown => {
            choices.selected = (choices.selected + VISIBLE_ROWS).min(len.saturating_sub(1))
        }
        KeyCode::Enter if len > 0 => {
            if let Some(models) = &picker.models {
                if let Some(item) = models.filtered_item(models.selected) {
                    action =
                        Action::SaveRoleModel((item.value != INHERIT).then(|| item.value.clone()));
                }
            } else {
                picker.open_models(&app.model_autocomplete_items);
            }
        }
        KeyCode::Esc => {
            if picker.models.take().is_none() {
                app.status = "Role model selection closed".to_owned();
                return Action::None;
            }
        }
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
            app.status = "Role model selection cancelled".to_owned();
            return Action::None;
        }
        _ => {
            if edit_query_line(&mut choices.query, &mut app.prompt_kill_ring, keymap, &key) {
                choices.refilter(ModelScope::All, &[], None, None);
                choices.selected = 0;
            }
        }
    }
    app.role_model_picker = Some(picker);
    action
}

pub(crate) fn save(mode: &mut SessionMode, tabs: &mut [Tab], active: usize, model: Option<String>) {
    let SessionMode::Local(local) = mode else {
        return;
    };
    let tab = &mut tabs[active];
    let Some(picker) = &mut tab.app.role_model_picker else {
        return;
    };
    let role = match picker.save_selected_model(model.as_deref()) {
        Ok(role) => role,
        Err(error) => {
            tab.app.status = sanitize_single_line(&format!("Could not save role model: {error:#}"));
            return;
        }
    };
    let parent = tab
        .app
        .current_model_value
        .as_deref()
        .unwrap_or(&tab.app.model_label);
    tab.app.status = format!("{role} · {}", picker.role_model_label(&role, parent));

    Arc::make_mut(&mut local.settings.settings)
        .subagents
        .set_user_role_model(&role, model.as_deref());
    for tab in tabs.iter().filter(|tab| tab.local_resources.is_some()) {
        let _ = tab
            .setting_tx
            .send(SessionSettingRequest::SubagentRoleModel {
                role: role.clone(),
                model: model.clone(),
            });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resources(directory: &Path) -> LocalTabResources {
        LocalTabResources {
            directory: directory.to_path_buf(),
            workspace_trusted: false,
            agent_user_dir: directory.join("agents"),
            prompt_paths: Vec::new(),
            skill_paths: Vec::new(),
            templates: Arc::default(),
            skills: Arc::default(),
            plugin_commands: Vec::new(),
        }
    }

    #[test]
    fn role_model_picker_accepts_navigation_typing_and_an_optional_role() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let resources = resources(directory.path());
        let mut app = App::new("OpenAI", None, "parent", String::new(), None);
        app.model_autocomplete_items =
            vec![prompt_model_autocomplete_item("openai", "child", None)];
        let press = |app: &mut App, code| {
            input::handle_key(app, KeyEvent::new(code, KeyModifiers::NONE), 80)
        };

        open_picker(&mut app, &resources, None)?;
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        let picker = app.role_model_picker.as_ref().context("role picker")?;
        assert_eq!(picker.role_for_model_list(), Some("explorer"));
        assert_eq!(
            picker.role_model_label("explorer", "parent"),
            "parent (inherited)"
        );
        assert!(matches!(
            press(&mut app, KeyCode::Enter),
            Action::SaveRoleModel(None)
        ));
        let settings_path = directory.path().join("settings.json");
        app.role_model_picker
            .as_mut()
            .context("role picker")?
            .save_selected_model(None)?;
        assert!(!settings_path.exists());

        press(&mut app, KeyCode::Enter);
        for ch in "child".chars() {
            press(&mut app, KeyCode::Char(ch));
        }
        let Action::SaveRoleModel(Some(model)) = press(&mut app, KeyCode::Enter) else {
            bail!("expected a model selection");
        };
        assert_eq!(model, "openai/child");
        app.role_model_picker
            .as_mut()
            .context("role picker")?
            .save_selected_model(Some(&model))?;
        let settings = VanoraSettings::read_for_user(directory.path());
        assert_eq!(settings.subagents.roles["explorer"].model, model);

        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Esc);
        assert!(
            app.role_model_picker
                .as_ref()
                .and_then(RoleModelPicker::role_for_model_list)
                .is_none()
        );

        open_picker(&mut app, &resources, Some("worker"))?;
        assert_eq!(
            app.role_model_picker
                .as_ref()
                .and_then(RoleModelPicker::role_for_model_list),
            Some("worker")
        );
        assert!(open_picker(&mut app, &resources, Some("unknown")).is_err());
        Ok(())
    }

    #[test]
    fn role_model_picker_aligns_long_and_saved_choices() -> Result<()> {
        widgets::init_test_theme();
        let directory = tempfile::tempdir()?;
        let mut app = App::new("Vanora", None, "parent", String::new(), None);
        let long_id = "deepseek/deepseek-v4.1-flash-1017";
        let long_name = "DeepSeek V4.1 Flash 1017";
        app.model_autocomplete_items = vec![
            prompt_model_autocomplete_item("vanora", long_id, Some(long_name)),
            prompt_model_autocomplete_item("vanora", "模型", Some("Short model")),
        ];
        open_picker(&mut app, &resources(directory.path()), Some("explorer"))?;
        let choices = app
            .role_model_picker
            .as_mut()
            .context("role picker")?
            .choices_mut();
        choices.selected = choices
            .filtered_position(&format!("vanora/{long_id}"))
            .context("DeepSeek model choice")?;

        let render = |width| {
            widgets::overlays::transcript_dock(&app, width, usize::from(width), usize::MAX)
                .0
                .iter()
                .map(|line| {
                    line.spans
                        .iter()
                        .map(|span| span.content.as_ref())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
        };
        let wide = render(100);
        let description_column = wide
            .iter()
            .find_map(|row| row.split_once(long_name))
            .map(|(prefix, _)| {
                assert!(prefix.starts_with(&format!("│ →   {long_id} (vanora)")));
                display_width(prefix)
            })
            .context("wide DeepSeek model row")?;
        for (label, name) in [
            ("│   ✓ Inherit", "Use the inherited model"),
            ("│     模型 (vanora)", "Short model"),
        ] {
            let (prefix, _) = wide
                .iter()
                .find_map(|row| row.split_once(name))
                .context("wide model row")?;
            assert!(prefix.starts_with(label));
            assert_eq!(display_width(prefix), description_column);
        }

        let narrow = render(32);
        let selected = narrow
            .iter()
            .find(|row| row.starts_with("│ →   deepseek/"))
            .context("narrow DeepSeek model row")?;
        assert!(selected.ends_with("… │"));
        assert_eq!(display_width(selected), 32);
        Ok(())
    }
}
