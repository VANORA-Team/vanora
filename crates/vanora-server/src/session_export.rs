use std::io::{self, BufWriter, Write};

use axum::{
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use tokio::sync::mpsc;
use vanora_core::{SessionId, SessionSnapshot, write_session_html};

use super::{
    ServerState, SessionAccessError, SessionHttpError, SessionManager, authenticate,
    authorize_http_session_id, recheck_session_grant,
};

const CHUNK_BYTES: usize = 64 * 1024;
const BUFFERED_CHUNKS: usize = 2;
const DOWNLOAD_CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

pub(super) async fn download_html(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate(&headers, &state)?;
    let session_id = authorize_http_session_id(&principal, &raw_session_id)?;

    let sessions = state.sessions.clone();
    let snapshot = tokio::task::spawn_blocking(move || {
        ensure_active(&sessions, session_id)?;
        sessions
            .store
            .load(session_id)
            .map_err(SessionAccessError::from)
    })
    .await;

    // Loading a large transcript can outlast a grant or overlap archival.
    // Authorize disclosure again before starting the response body.
    recheck_session_grant(&principal, session_id, &state.grants)?;
    ensure_active(&state.sessions, session_id).map_err(export_access_error)?;
    let snapshot = snapshot
        .map_err(|error| export_access_error(SessionAccessError::Failed(error.into())))?
        .map_err(export_access_error)?;

    let disposition = HeaderValue::from_str(&format!(
        "attachment; filename=\"vanora-session-{session_id}.html\""
    ))
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut response = html_body(snapshot).into_response();
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(DOWNLOAD_CSP),
    );
    Ok(response)
}

fn ensure_active(
    sessions: &SessionManager,
    session_id: SessionId,
) -> Result<(), SessionAccessError> {
    match sessions.archived_at(session_id) {
        Ok(None) => Ok(()),
        Ok(Some(_)) => Err(SessionAccessError::Archived(session_id)),
        Err(error) => Err(SessionAccessError::Failed(error)),
    }
}

fn export_access_error(error: SessionAccessError) -> SessionHttpError {
    match error {
        SessionAccessError::Failed(error) => {
            eprintln!("vanora: prepare session HTML download: {error:#}");
            SessionHttpError::Access(SessionAccessError::Failed(anyhow::anyhow!(
                "could not read the saved session"
            )))
        }
        error => SessionHttpError::Access(error),
    }
}

fn html_body(snapshot: SessionSnapshot) -> Body {
    let (sender, receiver) = mpsc::channel(BUFFERED_CHUNKS);
    let render = tokio::task::spawn_blocking(move || {
        let mut output = BufWriter::with_capacity(CHUNK_BYTES, HtmlChunks(sender));
        write_session_html(&snapshot, &mut output)?;
        output.flush()
    });
    // Surface renderer failure as a body error. Dropping the response closes
    // the receiver, so a disconnected client also releases a blocked writer.
    Body::from_stream(stream::try_unfold(
        (receiver, render),
        |(mut receiver, render)| async move {
            match receiver.recv().await {
                Some(chunk) => Ok(Some((chunk, (receiver, render)))),
                None => {
                    render.await.map_err(io::Error::other)??;
                    Ok::<_, io::Error>(None)
                }
            }
        },
    ))
}

struct HtmlChunks(mpsc::Sender<Bytes>);

impl Write for HtmlChunks {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let length = bytes.len().min(CHUNK_BYTES);
        if length == 0 {
            return Ok(0);
        }
        self.0
            .blocking_send(Bytes::copy_from_slice(&bytes[..length]))
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(length)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
