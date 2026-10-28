import { type Static, Type } from "typebox";
import { Value } from "typebox/value";
import type { SessionHost } from "../../core/session-host.ts";
import { StageSchema } from "../../core/session-host-state.ts";

const id = Type.Optional(Type.String());
export const RpcSubagentCommandSchema = Type.Union([
	Type.Object({
		id,
		type: Type.Literal("subagent_create"),
		parentId: Type.Optional(Type.String()),
		cwd: Type.Optional(Type.String()),
		name: Type.Optional(Type.String()),
		systemPrompt: Type.Optional(Type.String()),
		tools: Type.Optional(Type.Array(Type.String())),
		excludeTools: Type.Optional(Type.Array(Type.String())),
		entryId: Type.Optional(Type.String()),
	}),
	Type.Object({
		id,
		type: Type.Literal("subagent_send"),
		sessionId: Type.String(),
		message: Type.String(),
		behavior: Type.Optional(Type.Union([Type.Literal("steer"), Type.Literal("followUp")])),
		background: Type.Optional(Type.Boolean()),
	}),
	Type.Object({ id, type: Type.Literal("subagent_stage"), sessionId: Type.String(), stage: StageSchema }),
	Type.Object({ id, type: Type.Literal("subagent_open"), path: Type.String() }),
	Type.Object({ id, type: Type.Literal("subagent_list"), parentId: Type.Optional(Type.String()) }),
	Type.Object({ id, type: Type.Literal("subagent_inspect"), sessionId: Type.String() }),
	// Direct receivers confirm the returned deliveryId with subagent_ack.
	Type.Object({ id, type: Type.Literal("subagent_wait"), sessionId: Type.String() }),
	// Receipt confirmation does not accept the delegated work.
	Type.Object({ id, type: Type.Literal("subagent_ack"), sessionId: Type.String(), deliveryId: Type.String() }),
	Type.Object({ id, type: Type.Literal("subagent_stop"), sessionId: Type.String() }),
	Type.Object({ id, type: Type.Literal("subagent_close"), sessionId: Type.String() }),
	Type.Object({ id, type: Type.Literal("subagent_deliver"), sessionId: Type.String() }),
]);
export type RpcSubagentCommand = Static<typeof RpcSubagentCommandSchema>;

/** Native RPC commands do not replace the currently selected root session. */
export async function handleSubagentCommand(
	host: SessionHost,
	rootId: string,
	input: RpcSubagentCommand,
): Promise<object> {
	if (!Value.Check(RpcSubagentCommandSchema, input)) throw new Error("Invalid subagent command");
	switch (input.type) {
		case "subagent_create":
			return host.create({ ...input, parentId: input.parentId ?? rootId });
		case "subagent_send": {
			const session = await host.send(input.sessionId, input.message, {
				behavior: input.behavior,
				background: input.background,
				recipientId: rootId,
			});
			return input.background ? session : host.wait(input.sessionId, undefined, { reserveDelivery: true });
		}
		case "subagent_stage":
			return host.setStage(input.sessionId, input.stage);
		case "subagent_open":
			return host.open(input.path);
		case "subagent_list":
			return { sessions: host.list(input.parentId ?? rootId) };
		case "subagent_wait":
			return host.wait(input.sessionId, undefined, { reserveDelivery: true });
		case "subagent_ack":
			host.acknowledgeResult(input.sessionId, input.deliveryId);
			return { acknowledged: true };
		case "subagent_stop":
			return host.stop(input.sessionId);
		case "subagent_close":
			await host.close(input.sessionId);
			return host.inspect(input.sessionId);
		case "subagent_deliver":
			await host.deliver(input.sessionId);
			return host.inspect(input.sessionId);
		case "subagent_inspect":
			return host.inspect(input.sessionId);
	}
}
