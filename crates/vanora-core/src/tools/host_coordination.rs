//! Model access to Host discovery and user-approved delegation.

use serde_json::{Value, json};
use vanora_protocol::host_task::{HostCoordinationRequest, HostCoordinationResponse};

use crate::{
    InteractionClient, InteractionKind, InteractionResponse,
    model::ToolSpec,
    tools::{ToolResult, error_result, finalize_tool_result},
};

pub(crate) const TOOL_NAME: &str = "host_tasks";

pub(crate) fn definition() -> ToolSpec {
    ToolSpec {
        name: TOOL_NAME.to_owned(),
        description: "Discover configured Vanora Hosts, their workspaces, platform, hardware, availability, and purpose. Consider them proactively whenever another Host may suit the work. Use inspect to check whether the intended files are already present. If preparation is needed, actively investigate and propose a suitable way to make the intended files available, based on the real tools, access, project layout, and data size. Include any needed unpushed, uncommitted, or nested project files in that plan. Use existing authorizations and ask before actions that need user approval. Delegation itself submits the task and a file version, using code already present on the destination. The user approves the target, task, and expected version. Use status to follow a submitted task."
            .to_owned(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "operation": {"type": "string", "enum": ["discover", "inspect", "delegate", "status"]},
                "host": {"type": "string", "description": "Required for inspect, delegate, and status."},
                "workspace": {"type": "string", "description": "Required for inspect and delegate. Use the discovered target's exact path."},
                "task": {"type": "string", "description": "Required for delegate. Give the worker concrete instructions."},
                "reason": {"type": "string", "description": "Required for delegate. Explain why this host is suited to the work."},
                "working_directory": {"type": "string", "description": "Optional path within the workspace, using forward slashes. Omit to run at its root."},
                "version": {
                    "type": "object",
                    "description": "Required for delegate. Use source_workspace for the same files as the source session, destination_workspace if the user should review the files already present on the target, or expected with independently verified identity.",
                    "properties": {
                        "from": {"type": "string", "enum": ["source_workspace", "destination_workspace", "expected"]},
                        "version": {
                            "type": "object",
                            "properties": {
                                "sha256": {"type": "string"},
                                "files": {"type": "integer"},
                                "bytes": {"type": "integer"}
                            },
                            "required": ["sha256", "files", "bytes"],
                            "additionalProperties": false
                        }
                    },
                    "required": ["from"],
                    "additionalProperties": false
                },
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
