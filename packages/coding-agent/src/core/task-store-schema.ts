/** Runtime schemas for one persisted task store; restore validates every batch against them. */
import { Type } from "typebox";

/** The custom entry type a task store persists to; one entry per committed change. */
export const STORE_ENTRY = "vanora.task-store";
export const STORE_VERSION = 2;

export const RequestSchema = Type.Object({
	id: Type.String({ minLength: 1 }),
	text: Type.String(),
	status: Type.Union([Type.Literal("open"), Type.Literal("done"), Type.Literal("abandoned")]),
	createdAt: Type.Integer(),
});

const DoneItemSchema = Type.Object({
	claim: Type.String(),
	check: Type.Union([Type.Literal("test"), Type.Literal("check"), Type.Literal("diff"), Type.Literal("manual")]),
	target: Type.Optional(Type.String()),
});

const VisualSchema = Type.Object({
	claim: Type.String(),
	form: Type.Union([
		Type.Literal("ascii"),
		Type.Literal("wireframe"),
		Type.Literal("reference"),
		Type.Literal("text"),
		Type.Literal("sequence"),
	]),
	sourceQuote: Type.String(),
	capture: Type.Optional(
		Type.Union([
			Type.Literal("tui"),
			Type.Literal("webui"),
			Type.Literal("screenshot"),
			Type.Literal("text"),
			Type.Literal("none"),
		]),
	),
	// Sessions written before drafts were stored may still carry `captureSuggestion`; extra keys restore unchanged.
	draft: Type.Optional(Type.String()),
	draftPath: Type.Optional(Type.String()),
});

const ExpectationSchema = Type.Object({
	outcome: Type.String(),
	done: Type.Array(DoneItemSchema, { minItems: 1 }),
	assumptions: Type.Array(Type.String(), { minItems: 1 }),
	visuals: Type.Optional(Type.Array(VisualSchema, { minItems: 1 })),
});

export const TaskSchema = Type.Object({
	id: Type.String({ minLength: 1 }),
	requestId: Type.String({ minLength: 1 }),
	title: Type.String(),
	phase: Type.Union([
		Type.Literal("queued"),
		Type.Literal("drafting"),
		Type.Literal("awaiting_user"),
		Type.Literal("ready"),
		Type.Literal("active"),
		Type.Literal("integrating"),
		Type.Literal("done"),
		Type.Literal("abandoned"),
	]),
	priority: Type.Integer(),
	frozenAt: Type.Integer(),
	expectation: Type.Optional(ExpectationSchema),
	lease: Type.Array(Type.String()),
	worktreeId: Type.Optional(Type.String()),
	landings: Type.Array(Type.String()),
	doneResults: Type.Optional(
		Type.Array(
			Type.Object({
				index: Type.Integer(),
				passed: Type.Boolean(),
				at: Type.Integer(),
				detail: Type.Optional(Type.String()),
			}),
		),
	),
	/** The task-level review: one reviewer subtask's verdict over the whole task before delivery. */
	review: Type.Optional(
		Type.Object({
			verdict: Type.Union([Type.Literal("passed"), Type.Literal("issues_found"), Type.Literal("incomplete")]),
			subtaskId: Type.String(),
			assignmentId: Type.String(),
			at: Type.Integer(),
		}),
	),
	/** The lead assignment that runs this task; a restored session rebinds the lead through it. */
	leadAssignmentId: Type.Optional(Type.String()),
	/** The plan artifact a planner produced for this task; workers execute its steps. */
	plannerPath: Type.Optional(Type.String()),
	/** User-confirmed context that seeds the lead. */
	context: Type.Optional(Type.Array(Type.String(), { maxItems: 50 })),
	/** Findings the root established before task creation, so the lead does not repeat the scout. */
	scoutFindings: Type.Optional(Type.Array(Type.String(), { maxItems: 50 })),
	/** When the task entered the queue waiting for a slot; absent once it starts. */
	queuedAt: Type.Optional(Type.Integer()),
	/** When the task reached done or abandoned; an abandoned task that returns to drafting clears it. */
	settledAt: Type.Optional(Type.Integer()),
	/** A related request this task continues. */
	parentTaskId: Type.Optional(Type.String()),
	/** Legacy: the task that replaced this abandoned one; no longer written. */
	supersededBy: Type.Optional(Type.String()),
	/** Legacy: the commit the task's worktree branched from; no longer written. */
	baseSha: Type.Optional(Type.String()),
	/** Explicit prohibitions quoted from the user's request. */
	prohibitions: Type.Optional(Type.Array(Type.Object({ quote: Type.String(), paths: Type.Array(Type.String()) }))),
	createdAt: Type.Integer(),
});

export const SubtaskSchema = Type.Object({
	id: Type.String({ minLength: 1 }),
	taskId: Type.String({ minLength: 1 }),
	role: Type.Union([Type.Literal("scout"), Type.Literal("planner"), Type.Literal("worker"), Type.Literal("reviewer")]),
	ref: Type.Optional(Type.String()),
	agentId: Type.Optional(Type.String()),
	/** The scheduler assignment that runs this subtask; replaces the bridge's in-memory maps. */
	assignmentId: Type.Optional(Type.String()),
	worktreeId: Type.Optional(Type.String()),
	state: Type.Union([
		Type.Literal("queued"),
		Type.Literal("running"),
		Type.Literal("succeeded"),
		Type.Literal("failed"),
		Type.Literal("cancelled"),
		Type.Literal("interrupted"),
	]),
	attempt: Type.Integer(),
	/** Commands of a read-only role that changed the worktree, reverted by the harness. */
	violations: Type.Optional(
		Type.Array(
			Type.Object({
				at: Type.Integer(),
				command: Type.String(),
				files: Type.Array(Type.String()),
				reverted: Type.Optional(Type.Boolean()),
			}),
		),
	),
	/** A worker's changes outside its bounds: another task's lease or the user's prohibition. */
	boundViolations: Type.Optional(
		Type.Array(
			Type.Object({
				at: Type.Integer(),
				criterion: Type.Union([Type.Literal("lease"), Type.Literal("prohibition")]),
				files: Type.Array(Type.String()),
				taskId: Type.Optional(Type.String()),
				quote: Type.Optional(Type.String()),
			}),
		),
	),
	/** The harness commit after a worker succeeded. */
	commit: Type.Optional(
		Type.Object({
			attempt: Type.Integer(),
			at: Type.Integer(),
			sha: Type.Optional(Type.String()),
			error: Type.Optional(Type.String()),
		}),
	),
});

export const LandingSchema = Type.Object({
	id: Type.String({ minLength: 1 }),
	taskId: Type.String({ minLength: 1 }),
	worktreeId: Type.String({ minLength: 1 }),
	state: Type.Union([
		Type.Literal("checked"),
		Type.Literal("requested"),
		Type.Literal("rebased"),
		Type.Literal("merging"),
		Type.Literal("merged"),
	]),
	checkedAt: Type.Integer(),
	requestedAt: Type.Optional(Type.Integer()),
	/** The mainline commit the branch sits on. */
	baseSha: Type.Optional(Type.String()),
	/** The branch head the last check described. */
	headSha: Type.Optional(Type.String()),
});

export const PendingItemSchema = Type.Object({
	id: Type.String({ minLength: 1 }),
	taskId: Type.Optional(Type.String()),
	category: Type.Union([Type.Literal("acceptance"), Type.Literal("plan")]),
	/** What the answer decides; the orchestrator routes it by this. */
	kind: Type.Optional(
		Type.Union([
			Type.Literal("expectation"),
			Type.Literal("question"),
			Type.Literal("plan"),
			Type.Literal("delivery"),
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
	createdAt: Type.Integer(),
	answer: Type.Optional(Type.String()),
	answeredAt: Type.Optional(Type.Integer()),
});

export const StoreRecordKind = Type.Union([
	Type.Literal("request"),
	Type.Literal("task"),
	Type.Literal("subtask"),
	Type.Literal("pending"),
	Type.Literal("landing"),
]);

const StoreOpSchema = Type.Union([
	Type.Object({
		op: Type.Literal("put"),
		kind: StoreRecordKind,
		record: Type.Union([RequestSchema, TaskSchema, SubtaskSchema, PendingItemSchema, LandingSchema]),
	}),
	Type.Object({ op: Type.Literal("del"), kind: StoreRecordKind, id: Type.String({ minLength: 1 }) }),
]);

/** One committed change: a batch of operations applied together, written after they succeed. */
export const StoreBatchSchema = Type.Object({
	v: Type.Literal(STORE_VERSION),
	ownerId: Type.String({ minLength: 1 }),
	seq: Type.Integer({ minimum: 1 }),
	ops: Type.Array(StoreOpSchema, { minItems: 1 }),
});

/** Per-record schemas, keyed the same way as `op.kind`. */
export const RECORD_SCHEMAS = {
	request: RequestSchema,
	task: TaskSchema,
	subtask: SubtaskSchema,
	pending: PendingItemSchema,
	landing: LandingSchema,
} as const;
