/** Restore-only schema and types for task-store batches written before store version 2. */

import { Type } from "typebox";
import { LandingSchema, RequestSchema, SubtaskSchema, TaskSchema } from "./task-store-schema.ts";
import type { Landing, PendingItem, PendingKind, Request, Subtask, Task } from "./task-tree.ts";

export const LEGACY_STORE_VERSION_V1 = 1;

export type LegacyPendingKindV1 = "landing_request" | "landing_land";

/** The v1 shape only exists while restoring old session entries. */
export type LegacyPendingItemV1 = Omit<PendingItem, "kind"> & {
	kind?: PendingKind | LegacyPendingKindV1;
	landingId?: string;
};

export type LegacyStoreOpV1 =
	| { op: "put"; kind: "request"; record: Request }
	| { op: "put"; kind: "task"; record: Task }
	| { op: "put"; kind: "subtask"; record: Subtask }
	| { op: "put"; kind: "pending"; record: LegacyPendingItemV1 }
	| { op: "put"; kind: "landing"; record: Landing }
	| { op: "del"; kind: "request" | "task" | "subtask" | "pending" | "landing"; id: string };

export interface LegacyStoreBatchV1 {
	v: typeof LEGACY_STORE_VERSION_V1;
	ownerId: string;
	seq: number;
	ops: readonly LegacyStoreOpV1[];
}

export const LegacyPendingItemV1Schema = Type.Object({
	id: Type.String({ minLength: 1 }),
	taskId: Type.Optional(Type.String()),
	category: Type.Union([Type.Literal("acceptance"), Type.Literal("plan")]),
	kind: Type.Optional(
		Type.Union([
			Type.Literal("expectation"),
			Type.Literal("question"),
			Type.Literal("plan"),
			Type.Literal("delivery"),
			Type.Literal("landing_request"),
			Type.Literal("landing_land"),
			Type.Literal("blocked"),
		]),
	),
	question: Type.String(),
	options: Type.Array(
		Type.Object({
			id: Type.String(),
			label: Type.String(),
			effect: Type.Optional(Type.String()),
			branch: Type.Optional(Type.String()),
		}),
	),
	blocking: Type.Union([Type.Literal("global"), Type.Literal("task"), Type.Literal("none")]),
	blocksWhat: Type.Optional(Type.Array(Type.String())),
	landingId: Type.Optional(Type.String()),
	createdAt: Type.Integer(),
	answer: Type.Optional(Type.String()),
	answeredAt: Type.Optional(Type.Integer()),
});

const LegacyStoreOpV1Schema = Type.Union([
	Type.Object({
		op: Type.Literal("put"),
		kind: Type.Union([
			Type.Literal("request"),
			Type.Literal("task"),
			Type.Literal("subtask"),
			Type.Literal("pending"),
			Type.Literal("landing"),
		]),
		record: Type.Union([RequestSchema, TaskSchema, SubtaskSchema, LegacyPendingItemV1Schema, LandingSchema]),
	}),
	Type.Object({
		op: Type.Literal("del"),
		kind: Type.Union([
			Type.Literal("request"),
			Type.Literal("task"),
			Type.Literal("subtask"),
			Type.Literal("pending"),
			Type.Literal("landing"),
		]),
		id: Type.String({ minLength: 1 }),
	}),
]);

export const LegacyStoreBatchV1Schema = Type.Object({
	v: Type.Literal(LEGACY_STORE_VERSION_V1),
	ownerId: Type.String({ minLength: 1 }),
	seq: Type.Integer({ minimum: 1 }),
	ops: Type.Array(LegacyStoreOpV1Schema, { minItems: 1 }),
});
