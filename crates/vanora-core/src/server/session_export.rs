use std::{
    io::{self, BufWriter, Seek, Write},
    sync::Arc,
    time::Duration,
};

use crate::runtime::{SessionExportFormat, SessionId, write_session_html};
use axum::{
    Extension,
    body::{Body, Bytes},
    extract::{Path, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{IntoResponse, Response},
};
use futures_util::stream;
use tokio::sync::{
    OwnedSemaphorePermit, Semaphore,
    mpsc::{self, error::SendTimeoutError},
};

use crate::server::{
    access::AuthenticatedPrincipal,
    grants::SessionGrantStore,
    pairing::remote::{SocketAccess, revoked},
    sessions::SessionAccessError,
};
use crate::service::access::recheck_session_access;

use super::{
    ServerState, SessionHttpError, authenticate, authorize_http_session_id,
    read_exportable_http_session, saved_session_access_error,
};

const CHUNK_BYTES: usize = 64 * 1024;
const BUFFERED_CHUNKS: usize = 2;
/// How long a download waits for a client that does not read on.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);
const ACCESS_RECHECK: Duration = Duration::from_secs(1);
const DOWNLOAD_CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'";

/// Limits how many downloads are rendered at the same time, because each keeps
/// a blocking thread until its client has read it. Guests have slots of their
/// own, so they cannot make the user's own devices wait.
pub(crate) struct DownloadSlots {
    own_devices: Arc<Semaphore>,
    guests: Arc<Semaphore>,
}

impl Default for DownloadSlots {
    fn default() -> Self {
        Self {
            own_devices: Arc::new(Semaphore::new(8)),
            guests: Arc::new(Semaphore::new(4)),
        }
    }
}

impl DownloadSlots {
    async fn acquire(&self, principal: &AuthenticatedPrincipal) -> OwnedSemaphorePermit {
        let slots = match principal {
            AuthenticatedPrincipal::Owner | AuthenticatedPrincipal::Paired(_) => &self.own_devices,
            AuthenticatedPrincipal::Grant { .. } => &self.guests,
        };
        Arc::clone(slots)
            .acquire_owned()
            .await
            .expect("download slots are never closed")
    }
}

/// The client of a download, whose access can end before it has read all.
struct DownloadClient {
    principal: AuthenticatedPrincipal,
    session_id: SessionId,
    grants: Arc<SessionGrantStore>,
    access: Option<Extension<SocketAccess>>,
}

impl DownloadClient {
    async fn access_ended(self) {
        let Self {
            principal,
            session_id,
            grants,
            access,
        } = self;
        let checks = async {
            loop {
                tokio::time::sleep(ACCESS_RECHECK).await;
                if recheck_session_access(&principal, session_id, &grants).is_err() {
                    return;
                }
            }
        };
        tokio::select! {
            () = revoked(access) => {}
            () = checks => {}
        }
    }
}

pub(super) async fn download_html(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    access: Option<Extension<SocketAccess>>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate(&headers, &state)?;
    let session_id = authorize_http_session_id(&principal, &raw_session_id)?;

    let slot = state.downloads.acquire(&principal).await;
    let snapshot =
        read_exportable_http_session(&state, &principal, session_id, |snapshot, _| Ok(snapshot))
            .await?;

    let client = DownloadClient {
        principal,
        session_id,
        grants: Arc::clone(&state.grants),
        access,
    };
    let body = download_body(client, slot, move |output| {
        write_session_html(&snapshot, output)
    });
    attachment_response(session_id, SessionExportFormat::Html, body)
}

pub(super) async fn download_jsonl(
    State(state): State<ServerState>,
    Path(raw_session_id): Path<String>,
    access: Option<Extension<SocketAccess>>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate(&headers, &state)?;
    if matches!(principal, AuthenticatedPrincipal::Grant { .. }) {
        return Err(StatusCode::FORBIDDEN.into());
    }
    let session_id = authorize_http_session_id(&principal, &raw_session_id)?;
    let slot = state.downloads.acquire(&principal).await;
    let store = state.sessions.store.clone();
    let mut file =
        read_exportable_http_session(&state, &principal, session_id, move |snapshot, on_disk| {
            // Release the session file lock before streaming to a peer.
            let prepare = || -> anyhow::Result<_> {
                let mut file = tempfile::tempfile()?;
                if on_disk {
                    match store.export_jsonl(session_id, &mut file) {
                        Ok(_) => {}
                        Err(crate::runtime::SessionError::SessionNotFound(_)) => {
                            snapshot.write_jsonl(&mut file)?;
                        }
                        Err(error) => return Err(error.into()),
                    }
                } else {
                    snapshot.write_jsonl(&mut file)?;
                }
                file.rewind()?;
                Ok(file)
            };
            prepare().map_err(|error| saved_session_access_error(SessionAccessError::Failed(error)))
        })
        .await?;

    let client = DownloadClient {
        principal,
        session_id,
        grants: Arc::clone(&state.grants),
        access,
    };
    let body = download_body(client, slot, move |output| {
        io::copy(&mut file, output).map(|_| ())
    });
    attachment_response(session_id, SessionExportFormat::Jsonl, body)
}

fn attachment_response(
    session_id: SessionId,
    format: SessionExportFormat,
    body: Body,
) -> Result<Response, SessionHttpError> {
    let disposition = HeaderValue::from_str(&format!(
        "attachment; filename=\"vanora-session-{session_id}.{}\"",
        format.extension()
    ))
    .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let mut response = body.into_response();
    let headers = response.headers_mut();
    let content_type = match format {
        SessionExportFormat::Html => "text/html; charset=utf-8",
        SessionExportFormat::Jsonl => "application/x-ndjson",
    };
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    headers.insert(header::CONTENT_DISPOSITION, disposition);
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if matches!(format, SessionExportFormat::Html) {
        headers.insert(
            header::CONTENT_SECURITY_POLICY,
            HeaderValue::from_static(DOWNLOAD_CSP),
        );
    }
    Ok(response)
}

/// Generated HTML is served as an attachment on the authenticated API origin.
pub(super) async fn download_preview(
    State(state): State<ServerState>,
    Path((raw_session_id, preview_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, SessionHttpError> {
    let principal = authenticate(&headers, &state)?;
    let session_id = authorize_http_session_id(&principal, &raw_session_id)?;
    if !crate::runtime::valid_html_preview_id(&preview_id) {
        return Err(StatusCode::BAD_REQUEST.into());
    }
    let html = read_exportable_http_session(&state, &principal, session_id, move |snapshot, _| {
        crate::runtime::session_html_preview(&snapshot, &preview_id)
            .map_err(|error| saved_session_access_error(SessionAccessError::Failed(error)))?
            .map(str::to_owned)
            .ok_or_else(|| StatusCode::NOT_FOUND.into())
    })
    .await?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CONTENT_DISPOSITION, "attachment"),
            (header::CACHE_CONTROL, "no-store"),
            (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            (
                header::CONTENT_SECURITY_POLICY,
                "sandbox; default-src 'none'",
            ),
        ],
        html,
    )
        .into_response())
}

fn download_body(
    client: DownloadClient,
    slot: OwnedSemaphorePermit,
    write: impl FnOnce(&mut BufWriter<DownloadChunks>) -> io::Result<()> + Send + 'static,
) -> Body {
    let (sender, mut rendered) = mpsc::channel(BUFFERED_CHUNKS);
    let render = tokio::task::spawn_blocking(move || {
        // Taken for as long as this thread is.
        let _slot = slot;
        let mut output = BufWriter::with_capacity(CHUNK_BYTES, DownloadChunks(sender));
        write(&mut output)?;
        output.flush()
    });
    // The server polls a body only while its client reads. A task of its own
    // can also release the thread of a client that does not.
    let (sender, receiver) = mpsc::channel(1);
    let transfer = tokio::spawn(async move {
        let send = async move {
            while let Some(chunk) = rendered.recv().await {
                if let Err(error) = sender.send_timeout(chunk, STALL_TIMEOUT).await {
                    return Err(io::Error::from(match error {
                        SendTimeoutError::Timeout(_) => io::ErrorKind::TimedOut,
                        SendTimeoutError::Closed(_) => io::ErrorKind::BrokenPipe,
                    }));
                }
            }
            render.await.map_err(io::Error::other)?
        };
        tokio::select! {
            biased;
            () = client.access_ended() => Err(io::ErrorKind::PermissionDenied.into()),
            sent = send => sent,
        }
    });
    // Surface a failed transfer as a body error. Dropping the response closes
    // the receiver, so a disconnected peer also releases a blocked writer.
    Body::from_stream(stream::try_unfold(
        (receiver, transfer),
        |(mut receiver, transfer)| async move {
            match receiver.recv().await {
                Some(chunk) => Ok(Some((chunk, (receiver, transfer)))),
                None => {
                    transfer.await.map_err(io::Error::other)??;
                    Ok::<_, io::Error>(None)
                }
            }
        },
    ))
}

struct DownloadChunks(mpsc::Sender<Bytes>);

impl Write for DownloadChunks {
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
