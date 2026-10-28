import { createAgentSession, SessionManager, type ExtensionAPI } from "vanora";
import { createAgentSession as createSDK } from "vanora/sdk";
import { createModels, type ClientIdentity } from "vanora/ai";
import { Agent } from "vanora/agent";
import { Text } from "vanora/tui";
import { McpClient } from "vanora/mcp";
import { CodemodeSandbox } from "vanora/codemode";
import { Harness } from "vanora/durable";
import { RemoteExecutionEnv } from "vanora/env";
import { createHost } from "vanora/chord";

const identity: ClientIdentity = { userAgent: "detailed" };
const models = createModels({ identity });
const extension = (vanora: ExtensionAPI) => vanora.on("agent_start", () => {});
void [createAgentSession, createSDK, SessionManager, models, Agent, Text, McpClient, CodemodeSandbox,
	Harness, RemoteExecutionEnv, createHost, extension];
