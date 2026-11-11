import { ModelThinkingLevelSchema } from "@vanora/ai/providers/model-schema";
import { type Static, Type } from "typebox";
import { Value } from "typebox/value";
import type { SessionEntry } from "./session-manager.ts";

export const HOST_STATE = "pi.session-host.state";
export const HOST_CHILD = "pi.session-host.child";
export const HOST_RESULT = "pi.session-host.result";
export const HOST_DELIVERED = "pi.session-host.delivered";
export const HOST_REPORT = "pi.subagent-report";
/** A deleted child: written in its parent so a restore never reopens it. Data is the child's id. */
export const HOST_CHILD_DELETED = "vanora.session-host.child-deleted";
/**
 * A peer message between plain subagents, persisted in the recipient: the record keeps delivery
 * idempotent and carries the text, so a message lost with the in-memory queue is redelivered.
 */
export const HOST_MESSAGE = "vanora.session-host.message";
export const HostMessageSchema = Type.Object(
	{
		id: Type.String({ minLength: 1 }),
		from: Type.String({ minLength: 1 }),
		to: Type.String({ minLength: 1 }),
		text: Type.String({ minLength: 1, maxLength: 16000 }),
		at: Type.String({ minLength: 1 }),
	},
	{ additionalProperties: false },
);
export type HostMessage = Static<typeof HostMessageSchema>;

export const StageSchema = Type.Union([
	Type.Literal("working"),
	Type.Literal("waiting_review"),
	Type.Literal("waiting_acceptance"),
	Type.Literal("completed"),
]);
export const ResultSchema = Type.Object({
	sessionId: Type.String(),
	deliveryId: Type.Optional(Type.String()),
	status: Type.Union([
		Type.Literal("completed"),
		Type.Literal("failed"),
		Type.Literal("cancelled"),
		Type.Literal("interrupted"),
		Type.Literal("stalled"),
	]),
	output: Type.String(),
	error: Type.Optional(Type.String()),
});
export const StateSchema = Type.Object({
	parentId: Type.Optional(Type.String()),
	stage: StageSchema,
	execution: Type.Union([
		Type.Literal("idle"),
		Type.Literal("running"),
		Type.Literal("failed"),
		Type.Literal("cancelled"),
		Type.Literal("interrupted"),
		Type.Literal("stalled"),
	]),
	systemPrompt: Type.Optional(Type.String()),
	tools: Type.Optional(Type.Array(Type.String())),
	excludeTools: Type.Optional(Type.Array(Type.String())),
	model: Type.Optional(Type.String()),
	thinkingLevel: Type.Optional(ModelThinkingLevelSchema),
	delivery: Type.Optional(
		Type.Object({
			id: Type.String(),
			recipientId: Type.Optional(Type.String()),
			anchorId: Type.Optional(Type.String()),
			background: Type.Boolean(),
		}),
	),
});
export const ChildSchema = Type.Object({ id: Type.String(), path: Type.String() });
export const ReportSchema = Type.Object({
	id: Type.String(),
	result: ResultSchema,
	recipientId: Type.Optional(Type.String()),
	anchorId: Type.Optional(Type.String()),
	background: Type.Boolean(),
});
export type HostState = Static<typeof StateSchema>;
export type HostReport = Static<typeof ReportSchema>;

export function readHostState(entries: SessionEntry[]): HostState | undefined {
	const entry = entries.findLast((item) => item.type === "custom" && item.customType === HOST_STATE);
	if (entry?.type !== "custom") return undefined;
	if (!Value.Check(StateSchema, entry.data)) throw new Error("Invalid persisted session host state");
	return structuredClone(entry.data);
}
