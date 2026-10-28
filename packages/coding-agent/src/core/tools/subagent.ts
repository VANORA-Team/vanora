import { Type } from "typebox";
import { defineTool } from "../extensions/types.ts";
import type { SessionHost } from "../session-host.ts";
import { StageSchema } from "../session-host-state.ts";

/** The model-facing adapter uses the same host API as SDK and RPC callers. */
export function createSubagentTool(host: SessionHost, parentId: string) {
	return defineTool({
		name: "subagent",
		label: "Subagent",
		description:
			"Create or continue a persistent child conversation. Reuse sessionId for review feedback; do not create a replacement agent. Background work returns immediately and reports completion automatically. Do not poll. Only delegate when the user or applicable instructions request it.",
		promptSnippet: "Create, continue, inspect, or stop a persistent child conversation",
		exposure: "model-only",
		parameters: Type.Object({
			action: Type.Union(
				["create", "send", "inspect", "list", "wait", "stop", "close", "stage"].map((value) => Type.Literal(value)),
			),
			sessionId: Type.Optional(Type.String()),
			message: Type.Optional(Type.String()),
			name: Type.Optional(Type.String()),
			systemPrompt: Type.Optional(Type.String()),
			cwd: Type.Optional(Type.String()),
			tools: Type.Optional(Type.Array(Type.String())),
			excludeTools: Type.Optional(Type.Array(Type.String())),
			entryId: Type.Optional(Type.String()),
			background: Type.Optional(Type.Boolean()),
			behavior: Type.Optional(Type.Union([Type.Literal("steer"), Type.Literal("followUp")])),
			stage: Type.Optional(StageSchema),
		}),
		async execute(_toolCallId, params, signal) {
			if (signal?.aborted) throw new Error("Subagent call cancelled");
			let id = params.sessionId;
			if (params.action === "create") {
				const child = await host.create({
					parentId,
					cwd: params.cwd,
					name: params.name,
					systemPrompt: params.systemPrompt,
					tools: params.tools,
					excludeTools: params.excludeTools,
					entryId: params.entryId,
				});
				id = child.id;
			} else if (params.action !== "list") {
				if (!id) throw new Error("sessionId is required");
				if (host.inspect(id).parentId !== parentId)
					throw new Error("Session is not a child of the calling session");
			}
			if (signal?.aborted) {
				if (params.action === "create") await host.close(id!);
				throw new Error("Subagent call cancelled");
			}
			let output: unknown;
			if (params.action === "list") output = host.list(parentId);
			else if (params.action === "create" || params.action === "send") {
				if (params.action === "send" && !params.message) throw new Error("message is required");
				if (!params.message) output = host.inspect(id!);
				else {
					await host.send(id!, params.message, {
						behavior: params.behavior,
						recipientId: parentId,
						background: params.background,
					});
					if (params.background) output = host.inspect(id!);
					else {
						try {
							output = await host.wait(id!, signal);
						} catch (error) {
							if (signal?.aborted) await host.stop(id!);
							throw error;
						}
					}
				}
			} else if (params.action === "wait") output = await host.wait(id!, signal);
			else if (params.action === "stop") output = await host.stop(id!);
			else if (params.action === "close") {
				await host.close(id!);
				output = host.inspect(id!);
			} else if (params.action === "stage") {
				if (!params.stage) throw new Error("stage is required");
				output = host.setStage(id!, params.stage);
			} else output = host.inspect(id!);
			return {
				content: [{ type: "text", text: JSON.stringify(output) }],
				details: output,
				isError:
					typeof output === "object" && output !== null && "status" in output && output.status !== "completed",
			};
		},
	});
}
