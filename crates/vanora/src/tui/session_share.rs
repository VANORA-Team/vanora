//! Share the session visible in the current tab.

use super::*;
use crate::runtime::{SessionImport, SessionSnapshot, session_share::share_session};
use crate::tui::slash_commands::CommandContext;

pub(crate) fn share(ctx: &mut CommandContext<'_>, prompt: &str, argument: &str) -> bool {
    let argument = argument.trim();
    if !matches!(argument, "" | "--confirm") {
        return false;
    }
    let source = ctx.session_export_source();
    let tab = &mut ctx.tabs[ctx.active_tab];
    let Some(source) = source else {
        clear_submitted_command(&mut tab.app, prompt);
        tab.app.status = "There is no session to share".to_owned();
        return true;
    };
    if argument.is_empty() {
        tab.app.set_prompt("/share --confirm".to_owned());
        tab.app.status =
            "Anyone with the link can read this conversation. Press Enter to share.".to_owned();
        return true;
    }
    clear_submitted_command(&mut tab.app, prompt);
    if tab.app.session_share_pending {
        return true;
    }
    tab.app.session_share_pending = true;
    tab.app.status = "Sharing this conversation…".to_owned();
    let tab_id = tab.id;
    let events = ctx.event_tx.clone();
    tokio::spawn(async move {
        let result = async {
            let snapshot = load_session_snapshot(source).await?;
            share_session(&snapshot).await
        }
        .await
        .map_err(|error| format!("{error:#}"));
        if let Ok(link) = &result {
            spawn_clipboard_copy(
                &events,
                tab_id,
                link.clone(),
                false,
                ClipboardCopySource::SessionShare,
            );
        }
        let _ = events.send((tab_id, UiEvent::SessionShareFinished { result }));
    });
    true
}

pub(crate) async fn load_session_snapshot(
    source: SessionExportSource,
) -> Result<Arc<SessionSnapshot>> {
    match source {
        SessionExportSource::Local(reader) => {
            tokio::task::spawn_blocking(move || reader.share_snapshot()).await?
        }
        SessionExportSource::Remote { client, id } => {
            use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};

            let file = tokio::task::spawn_blocking(tempfile::tempfile).await??;
            let mut file = tokio::fs::File::from_std(file);
            client
                .download_session_jsonl(&id.to_string(), &mut file)
                .await?;
            file.flush().await?;
            file.rewind().await?;
            let file = file.into_std().await;
            tokio::task::spawn_blocking(move || {
                Ok(Arc::new(SessionImport::read_jsonl(file)?.into_snapshot()))
            })
            .await?
        }
    }
}
