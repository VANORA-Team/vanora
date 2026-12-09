//! Clicks on the status band. Every segment that names something the reader can change or look
//! into opens the place that does it: the model opens the model picker as `/model` does, the
//! compaction icon asks whether to compact now, the cache hit rate opens the session details as
//! `/session` does, the token speed opens the speed picker when the model has speeds, the plan
//! quota shows its next window, and the working directory is selected to copy.

use super::*;
use crate::tui::commands::manual_compaction_blocker;
use crate::tui::slash_commands::{CommandContext, PromptSubmission};
use crate::tui::widgets::status_line::{BandTarget, strip_verbatim_prefix};

/// Does what a press on `target` does. Commands run through the same dispatch a typed command
/// does, so a click and the command it stands for answer the same way, refusals included.
pub(crate) fn press_band_target(target: BandTarget, context: CommandContext<'_>, now: Instant) {
    let command = match target {
        BandTarget::Model => "/model",
        BandTarget::Cache => "/session",
        BandTarget::Agents => {
            let tab = &mut context.tabs[context.active_tab];
            if let Some(crate::tui::Action::Subagent(request)) = tab.app.focus_agents() {
                crate::tui::run::send_subagent_request(tab, request);
            }
            return;
        }
        BandTarget::Quota | BandTarget::Compact | BandTarget::Speed | BandTarget::Path => {
            let tab = &mut context.tabs[context.active_tab];
            match target {
                BandTarget::Quota => tab.app.cycle_plan_quota_window(),
                BandTarget::Compact => open_compact_confirm(&mut tab.app),
                BandTarget::Speed => {
                    open_speed_picker(&mut tab.app);
                }
                _ => select_band_path(tab, now),
            }
            return;
        }
    };
    context.tabs[context.active_tab].app.search = None;
    PromptSubmission::new(command.to_owned()).dispatch(context);
}

/// Opens the "Compact the context?" confirmation, or says why compaction cannot run now.
pub(crate) fn open_compact_confirm(app: &mut App) {
    if let Some(reason) = manual_compaction_blocker(app) {
        app.status = reason.to_owned();
        return;
    }
    app.search = None;
    app.compact_confirm = Some(0);
    app.cancel_prompt_autocomplete();
    app.status = "Compact the context? · Enter confirms · Esc keeps it".to_owned();
}

/// The current model's `provider/model` value when it offers speeds to pick from.
pub(crate) fn current_model_with_speeds(app: &App) -> Option<String> {
    let value = app.current_model_value.clone()?;
    let supported = if app.remote_access.is_some() {
        app.remote_fast_models.contains(&value)
    } else {
        let (provider, model) = model_picker_identity(&value);
        crate::runtime::codex_model_supports_fast(provider, model)
    };
    supported.then_some(value)
}

/// Opens the model picker straight on the current model's speeds, the step `/model` reaches after
/// a model with speeds is picked. `false` when the model has none, or the picker could not open
/// (its status says why).
pub(crate) fn open_speed_picker(app: &mut App) -> bool {
    let Some(value) = current_model_with_speeds(app) else {
        return false;
    };
    let selected = usize::from(app.model_speed == Some(ModelSpeed::Fast));
    open_model_picker(app);
    let Some(picker) = app.model_picker.as_mut() else {
        return false;
    };
    app.search = None;
    picker.speed = Some(ModelSpeedPicker {
        value,
        selected,
        standalone: true,
    });
    app.status = "Speed · ↑/↓ choose · Enter applies · Esc keeps it".to_owned();
    true
}

/// Selects the tab's full working directory, which the band may show shortened. With copy on
/// select it goes to the clipboard once the press settles; otherwise a right click or the copy
/// key copies it.
fn select_band_path(tab: &mut Tab, now: Instant) {
    let Some(root) = tab.autocomplete_root.as_deref() else {
        return;
    };
    let path = strip_verbatim_prefix(root).display().to_string();
    let app = &mut tab.app;
    app.band_path_selection = Some(path.clone());
    if app.copy_on_select {
        schedule_selection_copy(app, path, "Copying path…", now);
    } else {
        let key = app
            .keymap
            .current()
            .display_keys(keymap::MESSAGE_COPY)
            .to_lowercase();
        app.status = format!("Path selected · {key} or a right click copies it");
    }
}
