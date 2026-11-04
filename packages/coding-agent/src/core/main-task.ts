import { type Static, Type } from "typebox";
import { Value } from "typebox/value";
import type { SessionEntry } from "./session-manager.ts";

export const MAIN_TASK_ENTRY = "vanora.main-task";

const MainTaskStatusSchema = Type.Union([
	Type.Literal("off"),
	Type.Literal("pending_approval"),
	Type.Literal("running"),
	Type.Literal("awaiting_acceptance"),
	Type.Literal("accepted"),
	Type.Literal("rejected"),
]);
export type MainTaskStatus = Static<typeof MainTaskStatusSchema>;

const MainTaskResultSchema = Type.Object({
	summary: Type.String({ minLength: 1 }),
	evidence: Type.Array(Type.String({ minLength: 1 }), { minItems: 1 }),
	open: Type.Optional(Type.Array(Type.String())),
});
export type MainTaskResult = Static<typeof MainTaskResultSchema>;

const MainTaskSchema = Type.Object({
	id: Type.String({ minLength: 1 }),
	goal: Type.String({ minLength: 1 }),
	status: MainTaskStatusSchema,
	plan: Type.Optional(Type.String()),
	planEvidence: Type.Optional(Type.Array(Type.String())),
	result: Type.Optional(MainTaskResultSchema),
	createdAt: Type.Number({ minimum: 0 }),
	updatedAt: Type.Number({ minimum: 0 }),
});
export type MainTask = Static<typeof MainTaskSchema>;

/** Callers pass the active branch, not all entries from abandoned branches. */
export function readMainTask(entries: readonly SessionEntry[]): MainTask | undefined {
	const entry = entries.findLast((item) => item.type === "custom" && item.customType === MAIN_TASK_ENTRY);
	if (!entry || entry.type !== "custom") return undefined;
	if (!Value.Check(MainTaskSchema, entry.data)) throw new Error("Invalid persisted main task");
	return structuredClone(entry.data);
}

/** IDs and timestamps are supplied by the caller so transitions have no side effects. */
export function proposePlan(
	current: MainTask | undefined,
	goal: string,
	plan: string,
	identity: { id: string; now: number },
): MainTask {
	if (current && !["off", "accepted", "rejected"].includes(current.status))
		throw new Error(
			`已有正在运行的主任务（状态：${current.status}；目标：${current.goal.slice(0, 160)}），请先验收或放弃它。并行主任务需要新的 workspace，但当前版本尚未实现 workspace/多编排。`,
		);
	const task: MainTask = {
		id: identity.id,
		goal: goal.trim(),
		plan: plan.trim(),
		status: "pending_approval",
		createdAt: identity.now,
		updatedAt: identity.now,
	};
	if (!Value.Check(MainTaskSchema, task) || !task.plan) throw new Error("A goal and plan are required");
	return task;
}

function transition(task: MainTask | undefined, from: MainTaskStatus, status: MainTaskStatus, now: number): MainTask {
	if (!task || task.status !== from) throw new Error(`Main task must be ${from} before moving to ${status}`);
	return { ...structuredClone(task), status, updatedAt: now };
}

export function approvePlan(task: MainTask | undefined, now: number): MainTask {
	return transition(task, "pending_approval", "running", now);
}

export function rejectPlan(task: MainTask | undefined, now: number): MainTask {
	return transition(task, "pending_approval", "rejected", now);
}

export function submitResult(task: MainTask | undefined, result: MainTaskResult, now: number): MainTask {
	if (!Value.Check(MainTaskResultSchema, result))
		throw new Error("Main task submission requires a non-empty summary and at least one evidence item");
	return { ...transition(task, "running", "awaiting_acceptance", now), result: structuredClone(result) };
}

export function acceptResult(task: MainTask | undefined, now: number): MainTask {
	return transition(task, "awaiting_acceptance", "accepted", now);
}

/** Rework keeps the same identity and clears the prior submission; feedback delivery is a UI concern. */
export function rejectResult(task: MainTask | undefined, now: number): MainTask {
	const updated = transition(task, "awaiting_acceptance", "running", now);
	updated.result = undefined;
	return updated;
}

/** Abandoning ends this main task; it must not reopen writing as a rework transition would. */
export function abandonResult(task: MainTask | undefined, now: number): MainTask {
	return transition(task, "awaiting_acceptance", "rejected", now);
}
