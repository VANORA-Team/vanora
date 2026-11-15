/** One persistent store of requests, tasks, subtasks, branches and pending items, with the rules applied. */

import { minimatch } from "minimatch";
import { Value } from "typebox/value";
import {
	LEGACY_STORE_VERSION_V1,
	type LegacyPendingItemV1,
	LegacyPendingItemV1Schema,
	LegacyStoreBatchV1Schema,
	type LegacyStoreOpV1,
} from "./task-store-legacy-v1.ts";
import { RECORD_SCHEMAS, STORE_ENTRY, STORE_VERSION, StoreBatchSchema } from "./task-store-schema.ts";
import {
	admitsTask,
	type BoundViolation,
	CONFIRM_ANSWERS,
	type Expectation,
	expectationProblems,
	type Landing,
	moveSubtask,
	moveTask,
	type PendingItem,
	type PendingKind,
	type Prohibition,
	pendingOrder,
	queueOrder,
	type ReadOnlyViolation,
	type Request,
	type Subtask,
	type SubtaskState,
	type Task,
	type TaskPhase,
} from "./task-tree.ts";

/** The record kinds a store persists, mapped to their in-code shapes. */
type Records = {
	request: Request;
	task: Task;
	subtask: Subtask;
	pending: PendingItem;
	landing: Landing;
};

/** Kinds whose newer item is a redraft of the open one and replaces it. */
const REDRAFT_KINDS: Partial<Record<PendingKind, true>> = { expectation: true, delivery: true };

export type StoreKind = keyof typeof RECORD_SCHEMAS;

export type StoreOp =
	| { [K in StoreKind]: { op: "put"; kind: K; record: Records[K] } }[StoreKind]
	| { [K in StoreKind]: { op: "del"; kind: K; id: string } }[StoreKind];

/** Whether two write leases claim the same file; one writer per file at a time. */
export function leasesConflict(a: readonly string[], b: readonly string[]): boolean {
	return a.some((file) => b.includes(file));
}

/** Whether a prohibition path names `file`: the file itself, a directory (`dir` or `dir/`) above it, or a glob. */
export function pathMatches(path: string, file: string): boolean {
	const trimmed = path.replace(/^\.\//, "");
	if (/[*?[{]/.test(trimmed)) return minimatch(file, trimmed, { dot: true });
	const dir = trimmed.replace(/\/+$/, "");
	return file === dir || file.startsWith(`${dir}/`);
}

interface Snapshot {
	requests: Map<string, Request>;
	tasks: Map<string, Task>;
	subtasks: Map<string, Subtask>;
	pending: Map<string, PendingItem>;
	landings: Map<string, Landing>;
}

type RestorePendingItem = PendingItem | LegacyPendingItemV1;
type RestoreStoreOp = StoreOp | Extract<LegacyStoreOpV1, { op: "put"; kind: "pending" }>;

interface RestoreSnapshot {
	requests: Map<string, Request>;
	tasks: Map<string, Task>;
	subtasks: Map<string, Subtask>;
	pending: Map<string, RestorePendingItem>;
	landings: Map<string, Landing>;
}

interface RestoreBatch {
	version: number;
	seq: number;
	ops: readonly RestoreStoreOp[];
}

function emptyRestoreSnapshot(): RestoreSnapshot {
	return {
		requests: new Map(),
		tasks: new Map(),
		subtasks: new Map(),
		pending: new Map(),
		landings: new Map(),
	};
}

function replayRestoreOps(snapshot: RestoreSnapshot, ops: readonly RestoreStoreOp[], version: number): void {
	for (const op of ops) {
		if (op.op === "put") {
			const valid =
				version === LEGACY_STORE_VERSION_V1 && op.kind === "pending"
					? Value.Check(LegacyPendingItemV1Schema, op.record)
					: Value.Check(RECORD_SCHEMAS[op.kind], op.record);
			if (!valid) throw new Error(`A persisted task store entry is invalid`);
			switch (op.kind) {
				case "request":
					snapshot.requests.set(op.record.id, op.record);
					break;
				case "task":
					snapshot.tasks.set(op.record.id, op.record);
					break;
				case "subtask":
					snapshot.subtasks.set(op.record.id, op.record);
					break;
				case "pending":
					snapshot.pending.set(op.record.id, op.record);
					break;
				case "landing":
					snapshot.landings.set(op.record.id, op.record);
					break;
			}
			continue;
		}
		if (!op.id) throw new Error(`A persisted task store entry is invalid`);
		switch (op.kind) {
			case "request":
				snapshot.requests.delete(op.id);
				break;
			case "task":
				snapshot.tasks.delete(op.id);
				break;
			case "subtask":
				snapshot.subtasks.delete(op.id);
				break;
			case "pending":
				snapshot.pending.delete(op.id);
				break;
			case "landing":
				snapshot.landings.delete(op.id);
				break;
		}
	}
}

function persistedId(op: RestoreStoreOp): string {
	return op.op === "put" ? op.record.id : op.id;
}

function migrationError(item: LegacyPendingItemV1, message: string): never {
	throw new Error(`Task-store v1 migration failed for pending ${item.id}: ${message}`);
}

function requireLegacyLandingAssociation(
	item: LegacyPendingItemV1,
	snapshot: RestoreSnapshot,
): { task: Task; landing: Landing } {
	if (!item.taskId) migrationError(item, "the task association is missing");
	if (!item.landingId) migrationError(item, "the landing association is missing");
	const task = snapshot.tasks.get(item.taskId);
	if (!task) migrationError(item, `task ${item.taskId} does not exist in the final snapshot`);
	const landing = snapshot.landings.get(item.landingId);
	if (!landing) migrationError(item, `landing ${item.landingId} does not exist in the final snapshot`);
	if (landing.taskId !== task.id || !task.landings.includes(landing.id))
		migrationError(item, `landing ${landing.id} is not associated with task ${task.id}`);
	if (new Set(task.landings).size !== task.landings.length)
		migrationError(item, `task ${task.id} has duplicate landing references`);
	for (const taskLandingId of task.landings) {
		const taskLanding = snapshot.landings.get(taskLandingId);
		if (!taskLanding || taskLanding.taskId !== task.id)
			migrationError(item, `task ${task.id} references missing or unrelated landing ${taskLandingId}`);
	}
	for (const taskLanding of snapshot.landings.values()) {
		if (taskLanding.taskId === task.id && !task.landings.includes(taskLanding.id))
			migrationError(item, `landing ${taskLanding.id} is missing from task ${task.id}'s landing list`);
	}
	return { task, landing };
}

function requireCurrentPending(item: PendingItem): PendingItem {
	if (!Value.Check(RECORD_SCHEMAS.pending, item)) throw new Error("A persisted task store entry is invalid");
	return item;
}

function migrateLegacyPending(item: RestorePendingItem, snapshot: RestoreSnapshot): PendingItem {
	if (item.kind !== "landing_request" && item.kind !== "landing_land") {
		if ("landingId" in item) migrationError(item as LegacyPendingItemV1, "landingId is present on a non-legacy gate");
		return requireCurrentPending(item as PendingItem);
	}

	const landingId = item.landingId;
	if (!landingId) migrationError(item, "the landing association is missing");
	const { task, landing } = requireLegacyLandingAssociation(item, snapshot);
	if ((item.answer === undefined) !== (item.answeredAt === undefined))
		migrationError(item, "answer and answeredAt must either both be present or both be absent");
	const { kind: legacyKind, landingId: _legacyLandingId, ...rest } = item;
	const questionWithLanding = item.question.includes(landingId)
		? item.question
		: `${item.question}\n旧 landing 关联：${landingId}`;

	if (item.answer !== undefined) {
		// Answered v1 gates are history. Their answer already ran under the old lifecycle and must
		// never pass through today's delivery router during restore.
		return requireCurrentPending({ ...rest, question: questionWithLanding });
	}

	if (task.phase !== "integrating") migrationError(item, `task ${task.id} is ${task.phase}, expected integrating`);
	if (!task.leadAssignmentId)
		migrationError(item, `task ${task.id} has no lead assignment for current delivery routing`);
	if (landing.state !== "checked") migrationError(item, `landing ${landing.id} is ${landing.state}, expected checked`);
	if (legacyKind === "landing_request" && landing.requestedAt)
		migrationError(item, `landing ${landing.id} was already admitted, inconsistent with landing_request`);
	if (legacyKind === "landing_land" && !landing.requestedAt)
		migrationError(item, `landing ${landing.id} was not admitted, inconsistent with landing_land`);
	const activeLandings = [...snapshot.landings.values()].filter(
		(candidate) => candidate.taskId === task.id && candidate.state !== "merged",
	);
	if (activeLandings.length !== 1 || activeLandings[0]?.id !== landing.id)
		migrationError(
			item,
			`task ${task.id} has multiple active landings and current delivery routing cannot identify one`,
		);
	if (
		!item.options.some((option) => {
			const label = option.label.trim().toLowerCase();
			return CONFIRM_ANSWERS.has(label) || label.startsWith("批准：");
		})
	)
		migrationError(item, "no approval option can be handled by current delivery routing");

	const options = item.options.map((option) => {
		const label = option.label.trim().toLowerCase();
		return CONFIRM_ANSWERS.has(label) || label.startsWith("批准：")
			? { ...option, effect: "批准交付后自动接纳、rebase 并合入主线" }
			: option;
	});
	return requireCurrentPending({
		...rest,
		kind: "delivery",
		question: `旧版 ${legacyKind}（landing ${landingId}）已迁移为当前交付审批。批准后会自动接纳、rebase 并合入主线；其他回答会把任务交回 lead 修改。\n原问题：${item.question}`,
		options,
	});
}

function checkMigratedPending(items: readonly PendingItem[]): void {
	const openByTask = new Map<string, string>();
	for (const item of items) {
		if (item.answer !== undefined || !item.taskId) continue;
		const previous = openByTask.get(item.taskId);
		if (previous) {
			throw new Error(
				`Task-store v1 migration failed: task ${item.taskId} has multiple open decisions (${previous}, ${item.id})`,
			);
		}
		openByTask.set(item.taskId, item.id);
	}
}

export class TaskStore {
	private requests = new Map<string, Request>();
	private tasks = new Map<string, Task>();
	private subtasks = new Map<string, Subtask>();
	private pending = new Map<string, PendingItem>();
	private landings = new Map<string, Landing>();
	private sequence = 0;
	private readonly persist?: (seq: number, ops: readonly StoreOp[]) => void;
	private persistSeq = 0;
	private failed = false;

	constructor(persist?: (seq: number, ops: readonly StoreOp[]) => void) {
		this.persist = persist;
	}

	/**
	 * Rebuild a store from one session's entries. Entries owned by other sessions are skipped;
	 * an entry that does not validate is an error, not silently dropped data.
	 */
	static restore(
		entries: readonly unknown[],
		ownerId: string,
		persist?: (seq: number, ops: readonly StoreOp[]) => void,
	): TaskStore {
		const batches: RestoreBatch[] = [];
		let maxRecordSequence = 0;
		for (const entry of entries) {
			if (
				typeof entry !== "object" ||
				entry === null ||
				!("type" in entry) ||
				entry.type !== "custom" ||
				!("customType" in entry) ||
				entry.customType !== STORE_ENTRY
			) {
				continue;
			}
			const data = "data" in entry ? entry.data : undefined;
			if (
				typeof data !== "object" ||
				data === null ||
				!("ownerId" in data) ||
				(data as { ownerId: unknown }).ownerId !== ownerId
			) {
				continue;
			}
			if (!("v" in data)) throw new Error("A persisted task store entry is invalid");
			if (data.v === STORE_VERSION) {
				if (!Value.Check(StoreBatchSchema, data)) throw new Error("A persisted task store entry is invalid");
				const batch = data as { seq: number; ops: readonly StoreOp[] };
				batches.push({ version: STORE_VERSION, seq: batch.seq, ops: batch.ops });
			} else if (data.v === LEGACY_STORE_VERSION_V1) {
				if (!Value.Check(LegacyStoreBatchV1Schema, data))
					throw new Error("A persisted task store entry is invalid");
				const batch = data as { seq: number; ops: readonly LegacyStoreOpV1[] };
				batches.push({ version: LEGACY_STORE_VERSION_V1, seq: batch.seq, ops: batch.ops });
			} else {
				throw new Error(`A persisted task store entry has unsupported version ${String(data.v)}`);
			}
		}
		batches.sort((a, b) => a.seq - b.seq);
		const store = new TaskStore(persist);
		const needsMigration = batches.some((batch) => batch.version === LEGACY_STORE_VERSION_V1);
		const legacySnapshot = needsMigration ? emptyRestoreSnapshot() : undefined;
		let maxPersistSeq = 0;
		let previousSeq = 0;
		for (const batch of batches) {
			if (batch.seq === previousSeq) throw new Error(`A persisted task store sequence is duplicated: ${batch.seq}`);
			previousSeq = batch.seq;
			maxPersistSeq = Math.max(maxPersistSeq, batch.seq);
			for (const op of batch.ops) {
				const match = /-(\d+)$/.exec(persistedId(op));
				if (match) maxRecordSequence = Math.max(maxRecordSequence, Number(match[1]));
			}
			if (legacySnapshot) replayRestoreOps(legacySnapshot, batch.ops, batch.version);
			else store.replay(batch.ops as readonly StoreOp[]);
		}
		store.persistSeq = maxPersistSeq;
		if (legacySnapshot) {
			const migratedPending = [...legacySnapshot.pending.values()].map((item) =>
				migrateLegacyPending(item, legacySnapshot),
			);
			checkMigratedPending(migratedPending);
			for (const record of legacySnapshot.requests.values()) store.write({ op: "put", kind: "request", record });
			for (const record of legacySnapshot.tasks.values()) store.write({ op: "put", kind: "task", record });
			for (const record of legacySnapshot.subtasks.values()) store.write({ op: "put", kind: "subtask", record });
			for (const record of migratedPending) store.write({ op: "put", kind: "pending", record });
			for (const record of legacySnapshot.landings.values()) store.write({ op: "put", kind: "landing", record });
		}
		store.recoverSequence(maxRecordSequence);
		return store;
	}

	private nextId(prefix: string): string {
		this.sequence += 1;
		return `${prefix}-${this.sequence}`;
	}

	/** Validate every operation, change the maps, write one batch entry; roll back on write failure. */
	private apply(ops: readonly StoreOp[]): void {
		if (this.failed) throw new Error("The task store's storage failed; no further changes are accepted");
		for (const op of ops) {
			if (op.op === "put" && !Value.Check(RECORD_SCHEMAS[op.kind], op.record)) {
				throw new Error(`A record of kind ${op.kind} failed validation`);
			}
		}
		const snapshot: Snapshot | undefined = this.persist ? this.snapshot() : undefined;
		for (const op of ops) this.write(op);
		if (!this.persist) return;
		this.persistSeq += 1;
		try {
			this.persist!(this.persistSeq, ops);
		} catch {
			if (snapshot) this.replaceWith(snapshot);
			this.failed = true;
			throw new Error("The task store could not persist its last change and refused further changes");
		}
	}

	private snapshot(): Snapshot {
		return {
			requests: new Map(this.requests),
			tasks: new Map(this.tasks),
			subtasks: new Map(this.subtasks),
			pending: new Map(this.pending),
			landings: new Map(this.landings),
		};
	}

	private replaceWith(snapshot: Snapshot): void {
		this.requests = snapshot.requests;
		this.tasks = snapshot.tasks;
		this.subtasks = snapshot.subtasks;
		this.pending = snapshot.pending;
		this.landings = snapshot.landings;
	}

	private write(op: StoreOp): void {
		if (op.op === "put") {
			switch (op.kind) {
				case "request":
					this.requests.set(op.record.id, op.record);
					break;
				case "task":
					this.tasks.set(op.record.id, op.record);
					break;
				case "subtask":
					this.subtasks.set(op.record.id, op.record);
					break;
				case "pending":
					this.pending.set(op.record.id, op.record);
					break;
				case "landing":
					this.landings.set(op.record.id, op.record);
					break;
			}
		} else {
			switch (op.kind) {
				case "request":
					this.requests.delete(op.id);
					break;
				case "task":
					this.tasks.delete(op.id);
					break;
				case "subtask":
					this.subtasks.delete(op.id);
					break;
				case "pending":
					this.pending.delete(op.id);
					break;
				case "landing":
					this.landings.delete(op.id);
					break;
			}
		}
	}

	/** Restore-time application: validated ops go straight into the maps, nothing is written. */
	private replay(ops: readonly StoreOp[]): void {
		for (const op of ops) {
			if (op.op === "put" && !Value.Check(RECORD_SCHEMAS[op.kind], op.record)) {
				throw new Error(`A record of kind ${op.kind} failed validation`);
			}
			this.write(op);
		}
	}

	private recoverSequence(minimum = 0): void {
		let max = 0;
		for (const id of [
			...this.requests.keys(),
			...this.tasks.keys(),
			...this.subtasks.keys(),
			...this.pending.keys(),
			...this.landings.keys(),
		]) {
			const match = /-(\d+)$/.exec(id);
			if (match) max = Math.max(max, Number(match[1]));
		}
		this.sequence = Math.max(max, minimum);
	}

	addRequest(text: string, now = Date.now()): Request {
		const request: Request = { id: this.nextId("r"), text, createdAt: now, status: "open" };
		this.apply([{ op: "put", kind: "request", record: request }]);
		return request;
	}

	/** The open request carrying the same user words, or a new one; one original request per wording. */
	requestByText(text: string, now = Date.now()): Request {
		const existing = [...this.requests.values()].findLast(
			(request) => request.text === text && request.status === "open",
		);
		return existing ?? this.addRequest(text, now);
	}

	/**
	 * Create a task. With an `expectation` the task is born frozen — the user confirmed it at
	 * creation, so it lands in `ready` (or `queued` when slots are full) and never drafts; without
	 * one it starts in `drafting` and its lead aligns the expectation with the user.
	 */
	addTask(
		input: {
			requestId: string;
			title: string;
			priority?: number;
			context?: string[];
			scoutFindings?: string[];
			parentTaskId?: string;
			prohibitions?: Prohibition[];
			expectation?: Expectation;
			lease?: string[];
		},
		now = Date.now(),
	): Task {
		if (input.expectation) this.checkNewExpectation(input.expectation, input.lease ?? []);
		const task: Task = {
			id: this.nextId("t"),
			requestId: input.requestId,
			title: input.title,
			phase: "drafting",
			priority: input.priority ?? 0,
			frozenAt: 0,
			lease: [],
			landings: [],
			doneResults: [],
			...(input.context?.length ? { context: input.context } : {}),
			...(input.scoutFindings?.length ? { scoutFindings: input.scoutFindings } : {}),
			...(input.parentTaskId ? { parentTaskId: input.parentTaskId } : {}),
			...(input.prohibitions?.length ? { prohibitions: input.prohibitions } : {}),
			createdAt: now,
		};
		this.apply([{ op: "put", kind: "task", record: task }]);
		if (!input.expectation) return task;
		this.setExpectation(task.id, input.expectation, input.lease ?? []);
		return this.freezeExpectation(task.id, now);
	}

	setTaskLeadAssignment(taskId: string, assignmentId: string): Task {
		const updated = { ...this.requireTask(taskId), leadAssignmentId: assignmentId };
		this.apply([{ op: "put", kind: "task", record: updated }]);
		return updated;
	}

	taskByLeadAssignment(assignmentId: string): Task | undefined {
		return [...this.tasks.values()].find((task) => task.leadAssignmentId === assignmentId);
	}

	/** The plan a planner produced for a task; workers execute its steps. */
	setTaskPlannerPath(taskId: string, plannerPath: string): Task {
		const updated = { ...this.requireTask(taskId), plannerPath };
		this.apply([{ op: "put", kind: "task", record: updated }]);
		return updated;
	}

	setSubtaskAgent(id: string, agentId: string): Subtask {
		const updated = { ...this.requireSubtask(id), agentId };
		this.apply([{ op: "put", kind: "subtask", record: updated }]);
		return updated;
	}

	subtaskByAgent(agentId: string): Subtask | undefined {
		return [...this.subtasks.values()].find((subtask) => subtask.agentId === agentId);
	}

	setSubtaskAssignment(subtaskId: string, assignmentId: string): Subtask {
		const updated = { ...this.requireSubtask(subtaskId), assignmentId };
		this.apply([{ op: "put", kind: "subtask", record: updated }]);
		return updated;
	}

	/**
	 * Bind a subtask to the fresh agent that reruns it: the subtask id stays, the assignment and
	 * agent change, and the attempt counts one more run.
	 */
	rebindSubtask(subtaskId: string, assignmentId: string, agentId?: string): Subtask {
		const current = this.requireSubtask(subtaskId);
		if (current.state === "succeeded" || current.state === "cancelled")
			throw new Error(`Subtask ${subtaskId} is ${current.state}; only unfinished or failed work reruns`);
		const updated: Subtask = { ...current, assignmentId, state: "running", attempt: current.attempt + 1 };
		if (agentId) updated.agentId = agentId;
		else delete updated.agentId;
		this.apply([{ op: "put", kind: "subtask", record: updated }]);
		return updated;
	}

	subtaskByAssignment(assignmentId: string): Subtask | undefined {
		return [...this.subtasks.values()].find((subtask) => subtask.assignmentId === assignmentId);
	}

	subtasksOf(taskId: string): Subtask[] {
		return [...this.subtasks.values()].filter((subtask) => subtask.taskId === taskId);
	}

	/** One worktree per task: later dispatches default to it. */
	setTaskWorktree(taskId: string, worktreeId: string): Task {
		const updated = { ...this.requireTask(taskId), worktreeId };
		this.apply([{ op: "put", kind: "task", record: updated }]);
		return updated;
	}

	/** Record one verified expectation item; a later result replaces the earlier one. */
	recordDoneResult(taskId: string, index: number, passed: boolean, detail?: string, now = Date.now()): Task {
		const task = this.requireTask(taskId);
		const count = task.expectation?.done.length ?? 0;
		if (index < 0 || index >= count) throw new Error(`Done item ${index} is outside the expectation`);
		const results = (task.doneResults ?? []).filter((item) => item.index !== index);
		const updated = { ...task, doneResults: [...results, { index, passed, at: now, ...(detail ? { detail } : {}) }] };
		this.apply([{ op: "put", kind: "task", record: updated }]);
		return updated;
	}

	/** Record the task-level review verdict of one reviewer subtask. */
	setTaskReview(
		taskId: string,
		review: {
			verdict: "passed" | "issues_found" | "incomplete";
			subtaskId: string;
			assignmentId: string;
		},
		now = Date.now(),
	): Task {
		const task = this.requireTask(taskId);
		const updated = { ...task, review: { ...review, at: now } };
		this.apply([{ op: "put", kind: "task", record: updated }]);
		return updated;
	}

	/**
	 * The task-level review describes the content reviewers saw when it was recorded: a worker or
	 * planner that ran since, or an amendment, makes it stale, so delivery needs a fresh pass.
	 */
	clearTaskReview(taskId: string): void {
		const task = this.requireTask(taskId);
		if (task.review === undefined) return;
		const { review: _review, ...updated } = task;
		this.apply([{ op: "put", kind: "task", record: updated }]);
	}

	/** Complete means every expectation item passed and every branch landed. */
	taskComplete(taskId: string): boolean {
		const task = this.requireTask(taskId);
		const total = task.expectation?.done.length ?? 0;
		if (total === 0) return false;
		const passed = new Set((task.doneResults ?? []).filter((item) => item.passed).map((item) => item.index));
		if (passed.size < total) return false;
		return task.landings.every((id) => this.landings.get(id)?.state === "merged");
	}

	/** Walk the phase machine to done in one batch once every item passed and branch landed. */
	completeIfReady(taskId: string, now = Date.now()): Task | undefined {
		const task = this.tasks.get(taskId);
		if (!task || task.phase === "done" || task.phase === "abandoned") return undefined;
		if (!this.taskComplete(taskId)) return undefined;
		// Continue from where the task already is: a worker has usually moved a ready task active.
		const remaining: TaskPhase[] =
			task.phase === "drafting" || task.phase === "awaiting_user"
				? ["ready", "active", "integrating", "done"]
				: task.phase === "ready"
					? ["active", "integrating", "done"]
					: task.phase === "active"
						? ["integrating", "done"]
						: task.phase === "integrating"
							? ["done"]
							: [];
		if (remaining.length === 0) return undefined;
		const ops: StoreOp[] = [];
		let current: Task = task;
		for (const to of remaining) {
			current = moveTask(current, to, now);
			ops.push({ op: "put", kind: "task", record: current });
		}
		if (current.phase !== "done") return undefined;
		this.apply(ops);
		return current;
	}

	/** Delete a task with its subtasks, branches and pending decisions, in one batch. */
	removeTask(taskId: string): void {
		this.requireTask(taskId);
		const ops: StoreOp[] = [];
		for (const subtask of this.subtasksOf(taskId)) ops.push({ op: "del", kind: "subtask", id: subtask.id });
		for (const landing of [...this.landings.values()]) {
			if (landing.taskId === taskId) ops.push({ op: "del", kind: "landing", id: landing.id });
		}
		for (const item of [...this.pending.values()]) {
			if (item.taskId === taskId) ops.push({ op: "del", kind: "pending", id: item.id });
		}
		ops.push({ op: "del", kind: "task", id: taskId });
		this.apply(ops);
	}

	removeSubtask(subtaskId: string): void {
		this.requireSubtask(subtaskId);
		this.apply([{ op: "del", kind: "subtask", id: subtaskId }]);
	}

	addLanding(input: { taskId: string; worktreeId: string; baseSha?: string }): Landing {
		const task = this.requireTask(input.taskId);
		const landing: Landing = {
			id: this.nextId("pr"),
			taskId: input.taskId,
			worktreeId: input.worktreeId,
			state: "checked",
			checkedAt: 0,
			...(input.baseSha ? { baseSha: input.baseSha } : {}),
		};
		// Registering a landing is what starts integration; the branch is the task's exit work.
		const registered: Task = { ...task, landings: [...task.landings, landing.id] };
		const next = task.phase === "active" ? moveTask(registered, "integrating") : registered;
		this.apply([
			{ op: "put", kind: "landing", record: landing },
			{ op: "put", kind: "task", record: next },
		]);
		return landing;
	}

	requireLanding(id: string): Landing {
		const landing = this.landings.get(id);
		if (!landing) throw new Error(`Unknown branch: ${id}`);
		return landing;
	}

	listLandings(): Landing[] {
		return [...this.landings.values()];
	}

	updateLanding(id: string, patch: Partial<Omit<Landing, "id" | "taskId">>): Landing {
		const updated = { ...this.requireLanding(id), ...patch };
		this.apply([{ op: "put", kind: "landing", record: updated }]);
		return updated;
	}

	moveTask(id: string, to: TaskPhase, now = Date.now()): Task {
		const moved = moveTask(this.requireTask(id), to, now);
		this.apply([{ op: "put", kind: "task", record: moved }]);
		return moved;
	}

	/** Clear a task's recorded done conclusions: the expectation they graded is being re-drafted. */
	clearDoneResults(id: string): Task {
		const task = this.requireTask(id);
		if (!task.doneResults?.length) return task;
		const updated: Task = { ...task, doneResults: [] };
		this.apply([{ op: "put", kind: "task", record: updated }]);
		return updated;
	}

	/**
	 * Write an expectation round as a draft. Drafts stay writable so a second round can add what
	 * the code evidence changed; once the user froze it, the expectation is final and only the
	 * root's amendment can change it.
	 */
	setExpectation(id: string, expectation: Expectation, lease: string[]): Task {
		const task = this.requireTask(id);
		if (task.frozenAt > 0)
			throw new Error(`Task ${id}'s expectation is frozen; changes go through the root's orchestrator_task_amend`);
		this.checkNewExpectation(expectation, lease, id);
		const updated: Task = { ...task, expectation, lease };
		this.apply([{ op: "put", kind: "task", record: updated }]);
		return updated;
	}

	/** An expectation must be well-formed and its lease free of every other unfinished task's. */
	private checkNewExpectation(expectation: Expectation, lease: string[], excludeId?: string): void {
		const problems = expectationProblems(expectation);
		if (problems.length) throw new Error(`Invalid expectation: ${problems.join("; ")}`);
		const conflicting = [...this.tasks.values()].find(
			(other) =>
				other.id !== excludeId &&
				other.phase !== "done" &&
				other.phase !== "abandoned" &&
				leasesConflict(lease, other.lease),
		);
		if (conflicting) throw new Error(`Lease conflicts with task ${conflicting.id}`);
	}

	/** The unfinished task other than `taskId` whose lease holds one of `files`, if any. */
	leaseHolder(taskId: string, files: readonly string[]): { task: Task; file: string } | undefined {
		for (const other of this.tasks.values()) {
			if (other.id === taskId || other.phase === "done" || other.phase === "abandoned") continue;
			const file = files.find((candidate) => other.lease.includes(candidate));
			if (file) return { task: other, file };
		}
		return undefined;
	}

	/**
	 * Which of `files` a task's work may not touch: files in another unfinished task's lease, and
	 * files an explicit prohibition from the user's words names. Nothing else is out of bounds.
	 */
	outOfBounds(taskId: string, files: readonly string[], now = Date.now()): BoundViolation[] {
		const task = this.requireTask(taskId);
		const violations: BoundViolation[] = [];
		for (const other of this.tasks.values()) {
			if (other.id === taskId || other.phase === "done" || other.phase === "abandoned") continue;
			const held = files.filter((file) => other.lease.includes(file));
			if (held.length) violations.push({ at: now, criterion: "lease", files: held, taskId: other.id });
		}
		for (const prohibition of task.prohibitions ?? []) {
			const hit = files.filter((file) => prohibition.paths.some((path) => pathMatches(path, file)));
			if (hit.length) violations.push({ at: now, criterion: "prohibition", files: hit, quote: prohibition.quote });
		}
		return violations;
	}

	recordBoundViolations(subtaskId: string, violations: readonly BoundViolation[]): Subtask {
		const current = this.requireSubtask(subtaskId);
		const updated: Subtask = { ...current, boundViolations: [...(current.boundViolations ?? []), ...violations] };
		this.apply([{ op: "put", kind: "subtask", record: updated }]);
		return updated;
	}

	recordReadOnlyViolation(subtaskId: string, violation: ReadOnlyViolation): Subtask {
		const current = this.requireSubtask(subtaskId);
		const updated: Subtask = { ...current, violations: [...(current.violations ?? []), violation] };
		this.apply([{ op: "put", kind: "subtask", record: updated }]);
		return updated;
	}

	recordSubtaskCommit(subtaskId: string, commit: NonNullable<Subtask["commit"]>): Subtask {
		const updated: Subtask = { ...this.requireSubtask(subtaskId), commit };
		this.apply([{ op: "put", kind: "subtask", record: updated }]);
		return updated;
	}

	/**
	 * Freeze the draft expectation because the user confirmed it; the model has no tool for this.
	 * When five tasks are already in flight (`ready`, `active`, `integrating`), the confirmed task
	 * enters `queued` and moves to `ready` once a slot frees.
	 */
	freezeExpectation(id: string, now = Date.now()): Task {
		const task = this.requireTask(id);
		if (task.frozenAt > 0) return task;
		if (!task.expectation) throw new Error(`Task ${id} has no expectation to freeze`);
		const otherTasks = [...this.tasks.values()].filter((other) => other.id !== id);
		const admission = admitsTask(otherTasks);
		const targetPhase: TaskPhase = admission.admitted ? "ready" : "queued";
		let updated = task;
		if (updated.phase === "drafting" || updated.phase === "awaiting_user" || updated.phase === "queued") {
			updated = updated.phase === targetPhase ? updated : moveTask(updated, targetPhase, now);
		}
		if (updated.frozenAt === 0) updated = { ...updated, frozenAt: now };
		this.apply([{ op: "put", kind: "task", record: updated }]);
		return updated;
	}

	addSubtask(input: { taskId: string; role: Subtask["role"]; ref?: string; worktreeId?: string }): Subtask {
		this.requireTask(input.taskId);
		const subtask: Subtask = {
			id: this.nextId("s"),
			taskId: input.taskId,
			role: input.role,
			state: "queued",
			attempt: 0,
			...(input.ref ? { ref: input.ref } : {}),
			...(input.worktreeId ? { worktreeId: input.worktreeId } : {}),
		};
		this.apply([{ op: "put", kind: "subtask", record: subtask }]);
		return subtask;
	}

	moveSubtask(id: string, to: SubtaskState): Subtask {
		const moved = moveSubtask(this.requireSubtask(id), to);
		this.apply([{ op: "put", kind: "subtask", record: moved }]);
		return moved;
	}

	/**
	 * Raise one decision for the user. A task has at most one unanswered item: a redraft (a newer
	 * expectation or delivery) supersedes the open item of its kind; anything else is refused until
	 * the open item is answered, so an unanswered question is never dropped.
	 */
	addPending(input: Omit<PendingItem, "id" | "createdAt">, now = Date.now()): PendingItem {
		const ops: StoreOp[] = [];
		if (input.taskId) {
			for (const existing of this.openPending()) {
				if (existing.taskId !== input.taskId) continue;
				if (existing.kind !== input.kind || !input.kind || !REDRAFT_KINDS[input.kind])
					throw new Error(
						`Task ${input.taskId} already waits on the user for ${existing.kind ?? "a decision"} (${existing.id}); one open question per task`,
					);
				ops.push({
					op: "put",
					kind: "pending",
					record: { ...existing, answer: "superseded", answeredAt: now },
				});
			}
		}
		const item: PendingItem = { ...input, id: this.nextId("p"), createdAt: now };
		ops.push({ op: "put", kind: "pending", record: item });
		this.apply(ops);
		return item;
	}

	answerPending(id: string, answer: string, now = Date.now()): PendingItem {
		const item = this.pending.get(id);
		if (!item) throw new Error(`Unknown pending item: ${id}`);
		const answered = { ...item, answer, answeredAt: now };
		this.apply([{ op: "put", kind: "pending", record: answered }]);
		return answered;
	}

	/** Put a pending record back exactly as it was, undoing an answer; used when routing that answer failed. */
	restorePending(item: PendingItem): void {
		this.apply([{ op: "put", kind: "pending", record: item }]);
	}

	openPending(): PendingItem[] {
		return pendingOrder([...this.pending.values()]);
	}

	/** Answered decisions oldest first, optionally for one task; superseded items are not answers. */
	answeredPending(taskId?: string): PendingItem[] {
		return [...this.pending.values()]
			.filter(
				(item) =>
					item.answer !== undefined &&
					item.answer !== "superseded" &&
					(taskId === undefined || item.taskId === taskId),
			)
			.sort((a, b) => (a.answeredAt ?? 0) - (b.answeredAt ?? 0) || a.createdAt - b.createdAt);
	}

	unfinishedTasks(): Task[] {
		return [...this.tasks.values()].filter((task) => task.phase !== "done" && task.phase !== "abandoned");
	}

	/** The head of the queue: highest priority, then the one that queued earlier. */
	nextQueued(): Task | undefined {
		return queueOrder([...this.tasks.values()].filter((task) => task.phase === "queued"))[0];
	}

	allTasks(): Task[] {
		return [...this.tasks.values()];
	}

	requireSubtask(id: string): Subtask {
		const subtask = this.subtasks.get(id);
		if (!subtask) throw new Error(`Unknown subtask: ${id}`);
		return subtask;
	}

	requireTask(id: string): Task {
		const task = this.tasks.get(id);
		if (!task) throw new Error(`Unknown task: ${id}`);
		return task;
	}
}
