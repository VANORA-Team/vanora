//! The two-stage picker for user subagent model overrides.

use super::*;
use crate::slash_commands::CommandContext;
use vanora_core::runtime::{
    AgentScope, BUILTIN_AGENT_IDS, SubagentDefinition, SubagentModelSource, SubagentModels,
};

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
            ..Default::default()
        }];
        items.extend_from_slice(catalog);
        if saved != INHERIT && !catalog.iter().any(|item| item.value == saved) {
            items.push(PromptAutocompleteItem {
                value: saved.to_owned(),
                label: sanitize_single_line(saved),
                description: "Saved model · unavailable in the current catalog".to_owned(),
                ..Default::default()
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
        vanora_core::runtime::persist_subagent_role_model_at(&self.settings_path, &role, model)?;
        self.user_models.set_user_role_model(&role, model);
        self.effective_models.set_user_role_model(&role, model);
        self.models = None;
        Ok(role)
    }
}

fn role_item(id: &str, name: &str) -> PromptAutocompleteItem {
    PromptAutocompleteItem {
        value: id.to_owned(),
        label: name.to_owned(),
        ..Default::default()
    }
}

pub(crate) fn argument_suggestions(prefix: &str) -> Vec<PromptAutocompleteItem> {
    rank_prompt_autocomplete_items(
        prefix,
        BUILTIN_AGENT_IDS
            .into_iter()
            .map(|role| role_item(role, role)),
    )
}

/// Where the picker reads this machine's subagent roles and their saved models.
struct RoleSource {
    directory: PathBuf,
    user_config: PathBuf,
    workspace_trusted: bool,
}

impl RoleSource {
    fn for_tab(tab: &Tab) -> Result<Self> {
        let directory = tab
            .autocomplete_root
            .clone()
            .context("Role models are saved on this machine; open a tab on this machine's Core")?;
        let user_config = user_config_dir()?;
        let workspace_trusted =
            vanora_core::runtime::workspace_trust::WorkspaceTrustStore::new(user_config.clone())
                .status(&directory)?
                .allows_project_resources();
        Ok(Self {
            directory,
            user_config,
            workspace_trusted,
        })
    }
}

pub(crate) fn handle_command(ctx: &mut CommandContext<'_>, prompt: &str, argument: &str) -> bool {
    let tab = &mut ctx.tabs[ctx.active_tab];
    let argument = argument.trim();
    let role = (!argument.is_empty()).then_some(argument);
    let result = if argument.split_whitespace().count() > 1 {
        Err(anyhow::anyhow!("Use /role-models or /role-models <role>"))
    } else {
        RoleSource::for_tab(tab).and_then(|source| open_picker(&mut tab.app, &source, role))
    };
    if let Err(error) = result {
        tab.app.status = sanitize_single_line(&format!("{error:#}"));
    }
    clear_submitted_command(&mut tab.app, prompt);
    true
}

fn open_picker(app: &mut App, source: &RoleSource, role: Option<&str>) -> Result<()> {
    let user_config = source.user_config.as_path();
    let user_models = VanoraSettings::read_for_user(user_config).subagents;
    let (effective_models, scope) = if source.workspace_trusted {
        (
            VanoraSettings::read_for_workspace(&source.directory, user_config).subagents,
            AgentScope::Both,
        )
    } else {
        (user_models.clone(), AgentScope::User)
    };
    let definitions = vanora_core::runtime::discover_agents(
        user_config.join("agents"),
        source.directory.join(".vanora/agents"),
        scope,
    )?;
    let items = definitions
        .iter()
        .map(|definition| role_item(&definition.id, &definition.name))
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

pub(crate) fn save(tabs: &mut [Tab], active: usize, model: Option<String>) {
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

    // The open sessions on this machine's Core take the saved choice now; the Core reads it
    // from the settings for sessions it opens later.
    for tab in tabs.iter().filter(|tab| tab.autocomplete_root.is_some()) {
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

    fn resources(directory: &Path) -> RoleSource {
        RoleSource {
            directory: directory.to_path_buf(),
            user_config: directory.to_path_buf(),
            workspace_trusted: false,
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
        let picker = app.role_model_picker.as_ref().context("role picker")?;
        assert!(
            picker.choices().filtered_position("general").is_some(),
            "the general peer role must appear in /role-models"
        );
        assert!(
            picker.choices().filtered_position("default").is_none(),
            "the removed default role must not appear in /role-models"
        );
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

        open_picker(&mut app, &resources, Some("general"))?;
        assert_eq!(
            app.role_model_picker
                .as_ref()
                .and_then(RoleModelPicker::role_for_model_list),
            Some("general")
        );
        open_picker(&mut app, &resources, Some("worker"))?;
        assert_eq!(
            app.role_model_picker
                .as_ref()
                .and_then(RoleModelPicker::role_for_model_list),
            Some("worker")
        );
        for unavailable in ["default", "unknown"] {
            assert!(open_picker(&mut app, &resources, Some(unavailable)).is_err());
        }
        Ok(())
    }
}
