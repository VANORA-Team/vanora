//! Model access to Host discovery and user-approved delegation.

use crate::protocol::host_task::{HostCoordinationRequest, HostCoordinationResponse};
use serde_json::{Value, json};

use crate::runtime::{
    InteractionClient, InteractionKind, InteractionResponse,
    model::ToolSpec,
    tools::{ToolResult, error_result, finalize_tool_result},
};

pub(crate) const TOOL_NAME: &str = "host_tasks";

pub(crate) fn definition() -> ToolSpec {
    ToolSpec {
        name: TOOL_NAME.to_owned(),
        description: "Discover, select, delegate, and check status for tasks on configured remote Hosts. `discover` lists configured Hosts and capabilities. `select` opens a directory picker and returns a session selection ID plus bounded read-only evidence (equal fingerprints establish equality only within the probe scope). `delegate` submits the task for user approval in the selected directory as-is without copying or synchronizing code or requiring matching repositories. `status` reports progress for a submitted task."
            .to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "operation": {"type": "string", "enum": ["discover", "select", "delegate", "status"]},
                "host": {"type": "string", "description": "Required for status. Optional for select to preselect a Host in the UI."},
                "selection": {"type": "string", "description": "Selection ID returned by select in this session. Required for delegate."},
                "task": {"type": "string", "description": "Required for delegate. Worker assignment and expected result."},
                "reason": {"type": "string", "description": "Required for delegate. Reason for selecting this Host."},
                "id": {"type": "string", "description": "Required for status. ID of the submitted task."}
            },
            "required": ["operation"],
            "additionalProperties": false
        }),
        constrained_sampling: None,
        execution_mode: None,
    }
}

pub(crate) async fn execute(
    input: &Value,
    interaction: Option<&InteractionClient>,
    can_delegate: bool,
) -> ToolResult {
    let Some(interaction) = interaction.filter(|client| client.host_coordination_available())
    else {
        return error_result("Host coordination requires an attached Vanora frontend".to_owned());
    };
    let request = match serde_json::from_value::<HostCoordinationRequest>(input.clone()) {
        Ok(request) => request,
        Err(error) => return error_result(format!("invalid Host request: {error}")),
    };
    if !can_delegate && matches!(request, HostCoordinationRequest::Delegate { .. }) {
        return error_result("Host delegation is unavailable in plan mode".to_owned());
    }
    match interaction
        .request(InteractionKind::HostCoordination { request })
        .await
    {
        Ok(InteractionResponse::HostCoordination(HostCoordinationResponse {
            value: Some(value),
            error: None,
        })) => finalize_tool_result(ToolResult::text(value.to_string(), false)),
        Ok(InteractionResponse::HostCoordination(HostCoordinationResponse {
            error: Some(error),
            ..
        })) => error_result(error),
        Ok(_) => error_result("Host coordination returned an invalid reply".to_owned()),
        Err(error) => error_result(format!("Host coordination failed: {error:#}")),
    }
}
