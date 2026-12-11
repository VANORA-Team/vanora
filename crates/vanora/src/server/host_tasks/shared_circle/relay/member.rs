//! Open a scoped Core request through a certificate-pinned Relay tunnel.

use axum::{
    Json,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header},
    response::IntoResponse,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    client::relay::{service_url, shared_circle_client},
    protocol::shared_circle::SharedCircleCredential,
    server::access::authorize,
};

use super::{ServerState, TaskError, Ticket, authority_client, endpoint, read_json};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Request {
    relay_url: String,
    access_token: String,
    host_id: String,
    operation: Operation,
}

#[derive(Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
enum Operation {
    Workspaces,
    Tasks,
    Status {
        task_id: Uuid,
    },
    Run {
        workspace_id: Uuid,
        task_id: Uuid,
        prompt: String,
    },
    Cancel {
        task_id: Uuid,
    },
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Device {
    host_id: String,
    certificate: String,
    publication_id: Uuid,
}

pub(super) async fn request(
    State(state): State<ServerState>,
    headers: HeaderMap,
    Path(circle): Path<Uuid>,
    Json(request): Json<Request>,
) -> Result<impl IntoResponse, TaskError> {
    authorize(&headers, &state.owner_token)?;
    let relay = service_url(&request.relay_url)?;
    let circle_text = circle.to_string();
    let authority = authority_client()?;
    let devices: Vec<Device> = read_json(
        authority
            .get(endpoint(
                &relay,
                &["shared-circles", &circle_text, "devices"],
            )?)
            .bearer_auth(&request.access_token),
    )
    .await?;
    let device = devices
        .into_iter()
        .find(|device| device.host_id == request.host_id)
        .ok_or(StatusCode::NOT_FOUND)?;
    let ticket: Ticket = read_json(
        authority
            .post(endpoint(
                &relay,
                &["shared-circles", &circle_text, "tickets"],
            )?)
            .bearer_auth(&request.access_token)
            .json(&json!({"kind":"connect","hostId":device.host_id})),
    )
    .await?;
    if ticket.publication_id != Some(device.publication_id) {
        return Err(StatusCode::CONFLICT.into());
    }
    let (http, local, _tunnel) = shared_circle_client(
        relay.as_str(),
        &device.host_id,
        &device.certificate,
        ticket.bearer_token.clone(),
    )
    .await?;
    let base = format!("{local}/v2/shared-circles/{circle}");
    let credential: SharedCircleCredential = read_json(
        http.post(format!("{base}/relay-credential"))
            .bearer_auth(ticket.bearer_token),
    )
    .await?;
    let call = match request.operation {
        Operation::Workspaces => http.get(format!("{base}/workspaces")),
        Operation::Tasks => http.get(format!("{base}/tasks")),
        Operation::Status { task_id } => http.get(format!("{base}/tasks/{task_id}")),
        Operation::Run {
            workspace_id,
            task_id,
            prompt,
        } => http
            .put(format!("{base}/workspaces/{workspace_id}/tasks/{task_id}"))
            .json(&json!({"prompt":prompt})),
        Operation::Cancel { task_id } => http.delete(format!("{base}/tasks/{task_id}")),
    };
    let body: Value = read_json(call.bearer_auth(credential.bearer_token)).await?;
    Ok(([(header::CACHE_CONTROL, "no-store")], Json(body)))
}
