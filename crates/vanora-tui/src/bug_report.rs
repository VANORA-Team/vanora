//! Consent and submission for the /bug command.

use super::*;
use crate::{session_share::load_session_snapshot, slash_commands::CommandContext};
use vanora_core::runtime::bug_report::submit_bug_report;

pub(crate) struct BugReportPrompt {
    pub(crate) description: String,
    source: Option<SessionExportSource>,
    tab_id: usize,
    events: mpsc::UnboundedSender<(usize, UiEvent)>,
    pub(crate) selected: usize,
}

impl BugReportPrompt {
    pub(crate) fn choices(&self) -> &[&'static str] {
        if self.source.is_some() {
            &["Send diagnostics only", "Send with conversation", "Cancel"]
        } else {
            &["Send diagnostics only", "Cancel"]
        }
    }

    pub(crate) fn submit(self, app: &mut App) {
        if self.selected == self.choices().len() - 1 {
            app.status = "Bug report canceled".to_owned();
            return;
        }
        let include_session = self.selected == 1;
        app.bug_report_pending = true;
        app.status = "Sending private bug report…".to_owned();
        tokio::spawn(async move {
            let result = async {
                let snapshot = match self.source {
                    Some(source) => match load_session_snapshot(source).await {
                        Ok(snapshot) => Some(snapshot),
                        Err(error) if include_session => return Err(error),
                        Err(_) => None,
                    },
                    None => None,
                };
                submit_bug_report(snapshot.as_deref(), &self.description, include_session).await
            }
            .await
            .map_err(|error| format!("{error:#}"));
            let report_id = result.as_ref().ok().cloned();
            let _ = self
                .events
                .send((self.tab_id, UiEvent::BugReportFinished { result }));
            if let Some(id) = report_id {
                spawn_clipboard_copy(
                    &self.events,
                    self.tab_id,
                    id,
                    false,
                    ClipboardCopySource::BugReport,
                );
            }
        });
    }
}

pub(crate) fn report_bug(ctx: &mut CommandContext<'_>, prompt: &str, description: &str) -> bool {
    let source = ctx.session_export_source();
    let tab = &mut ctx.tabs[ctx.active_tab];
    clear_submitted_command(&mut tab.app, prompt);
    if tab.app.bug_report_pending {
        tab.app
            .report_diagnostic("A bug report is already being sent", Duration::from_secs(3));
        return true;
    }
    let grant = tab
        .app
        .remote_access
        .as_ref()
        .is_some_and(|access| access.session_id().is_some());
    tab.app.bug_report_prompt = Some(BugReportPrompt {
        description: description.trim().to_owned(),
        source: if grant { None } else { source },
        tab_id: tab.id,
        events: ctx.event_tx.clone(),
        selected: 0,
    });
    tab.app.status = "Review what to include in the private bug report".to_owned();
    true
}
