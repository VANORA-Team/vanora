//! Open a session's generated HTML in the browser on the TUI's machine.

use std::{sync::Arc, time::Duration};

use crate::runtime::valid_html_preview_id;
use anyhow::{Context, Result, anyhow};
use axum::{
    Router,
    http::header,
    response::{IntoResponse, Response},
    routing::get,
};
use tokio::{net::TcpListener, sync::mpsc};

use crate::tui::{SessionMode, Tab, UiEvent, open_url};

pub(crate) fn preview_info(
    detail: &crate::tui::ToolCallDetails,
) -> Option<crate::runtime::HtmlPreviewInfo> {
    if !matches!(detail.name.as_str(), "create_preview" | "publish_preview") || detail.is_error {
        return None;
    }
    let info = serde_json::from_value::<crate::runtime::HtmlPreviewInfo>(
        detail.result_details.as_ref()?.get("htmlPreview")?.clone(),
    )
    .ok()?;
    valid_html_preview_id(&info.id).then_some(info)
}

pub(crate) const LINK_PREFIX: &str = "vanora-preview:";
const PREVIEW_LIFETIME: Duration = Duration::from_secs(15 * 60);
const VIEWER_CSP: &str = "default-src 'none'; frame-src 'self'; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";
const DOCUMENT_CSP: &str = "sandbox allow-scripts; default-src 'none'; script-src 'unsafe-inline'; style-src 'unsafe-inline'; img-src data: blob:; font-src data:; base-uri 'none'; form-action 'none'";

pub(crate) fn open(
    tab: &mut Tab,
    mode: &SessionMode,
    event_tx: &mpsc::UnboundedSender<(usize, UiEvent)>,
    id: &str,
) {
    if !valid_html_preview_id(id) {
        tab.app.status = "This preview is unavailable".to_owned();
        return;
    }
    let client = match mode {
        SessionMode::Local(_) => None,
        SessionMode::Remote(remote) => Some(remote.client.clone()),
    };
    let remote_session_id = tab.remote_session_id.clone();
    let reader = tab.session_reader.clone();
    let tab_id = tab.id;
    let id = id.to_owned();
    let event_tx = event_tx.clone();
    tab.app.status = "Opening HTML preview…".to_owned();
    tokio::spawn(async move {
        let result = async {
            let html = if let Some(client) = client {
                let session_id = remote_session_id.context("Remote preview needs a session ID")?;
                client.download_html_preview(&session_id, &id).await?
            } else {
                let reader = reader.context("This tab has no session reader")?;
                tokio::task::spawn_blocking(move || reader.html_preview(&id))
                    .await
                    .context("Read HTML preview")??
                    .context("Preview not found on the current session branch")?
            };
            open_browser(html).await
        }
        .await;
        let _ = event_tx.send((
            tab_id,
            UiEvent::HtmlPreviewOpened(result.map_err(|error| format!("{error:#}"))),
        ));
    });
}

async fn open_browser(html: String) -> Result<()> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .context("Bind local HTML preview listener")?;
    let address = listener.local_addr()?;
    let path = format!("/{}", uuid::Uuid::new_v4());
    let router = preview_router(&path, html);
    open_url(&format!("http://{address}{path}")).map_err(|error| anyhow!(error))?;
    tokio::spawn(async move {
        let _ = tokio::time::timeout(
            PREVIEW_LIFETIME,
            axum::serve(listener, router).into_future(),
        )
        .await;
    });
    Ok(())
}

fn preview_router(path: &str, html: String) -> Router {
    let document_path = format!("{path}/document");
    let viewer: Arc<str> = format!(
        r#"<!doctype html><html><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Vanora HTML preview</title>
<style>html,body{{margin:0;height:100%}}iframe{{border:0;width:100%;height:100%;display:block}}</style>
</head><body><iframe title="HTML preview" sandbox="allow-scripts" src="{document_path}"></iframe></body></html>"#
    )
    .into();
    let document: Arc<str> = html.into();
    Router::new()
        .route(path, get(move || async move { page(VIEWER_CSP, &viewer) }))
        .route(
            &document_path,
            get(move || async move { page(DOCUMENT_CSP, &document) }),
        )
}

fn page(csp: &'static str, html: &str) -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
            (header::REFERRER_POLICY, "no-referrer"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (header::CONTENT_SECURITY_POLICY, csp),
        ],
        html.to_owned(),
    )
        .into_response()
}
