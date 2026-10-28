import { AgentSession, type ExtensionAPI } from "vanora";
import { SessionManager } from "vanora/sdk";
import { Agent } from "vanora/agent";
import { createModels } from "vanora/ai";
import { CodemodeSandbox } from "vanora/codemode";
import { Text } from "vanora/tui";

export default function (vanora: ExtensionAPI): void {
	vanora.events.emit("vanora-shared-modules", { AgentSession, SessionManager, Agent, Text, createModels, CodemodeSandbox });
}
