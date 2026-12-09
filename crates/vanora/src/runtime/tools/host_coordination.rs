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
        description: "Discover configured Vanora Hosts and their capabilities. Use select to let the user browse and choose a directory on a Host, or choose a temporary directory, without typing a path or opening a workspace tab. Select returns a selection ID and bounded, read-only code evidence for the selected location and the source. Always use that evidence to judge whether there is code at the destination and whether it is the same as the source, even if the task needs no code. State any uncertainty or scope limits; equal fingerprints only establish equality within the reported probe scope. Tell the user what you found and what you recommend doing in the conversation before calling delegate. Delegate uses that selection and asks for normal task approval. Code findings are not an admission requirement. Use the selected directory as-is: do not transfer, copy, fetch, or synchronize code as part of dispatch. Use status to follow a submitted task."
            .to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "operation": {"type": "string", "enum": ["discover", "select", "delegate", "status"]},
                "host": {"type": "string", "description": "Required for status. Optional for select to preselect a Host in the UI."},
                "selection": {"type": "string", "description": "Required for delegate. Use the selection ID returned by select in this session."},
                "task": {"type": "string", "description": "Required for delegate. Give the worker concrete instructions, including what result to report."},
                "reason": {"type": "string", "description": "Required for delegate. Explain why this Host is suited to the work."},
                "id": {"type": "string", "description": "Required for status. Use a submitted task ID."}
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
        return error_result("Finish planning before proposing a Host task".to_owned());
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
