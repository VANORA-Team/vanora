/** Runtime schemas for one persisted task store; restore validates every batch against them. */
import { Type } from "typebox";

/** The custom entry type a task store persists to; one entry per committed change. */
export const STORE_ENTRY = "vanora.task-store";
export const STORE_VERSION = 1;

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
	captureSuggestion: Type.Optional(Type.String()),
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
	/** The lead assignment that runs this task; a restored session rebinds the lead through it. */
	leadAssignmentId: Type.Optional(Type.String()),
	/** The plan artifact a planner produced for this task; workers execute its steps. */
	plannerPath: Type.Optional(Type.String()),
	/** When the task entered the queue waiting for a slot; absent once it starts. */
	queuedAt: Type.Optional(Type.Integer()),
	/** When the task reached a terminal phase (done or abandoned); absent while it can still run. */
	settledAt: Type.Optional(Type.Integer()),
	/** The task this one continues; set for amendments after work started and related new requests. */
	parentTaskId: Type.Optional(Type.String()),
	/** The task that replaced this abandoned one. */
	supersededBy: Type.Optional(Type.String()),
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

export const StoreRecordKind = Type.Union([
	Type.Literal("request"),
	Type.Literal("task"),
	Type.Literal("subtask"),
	Type.Literal("pending"),
	Type.Literal("landing"),
]);

const StoreOpSchema = Type.Object({
	op: Type.Union([Type.Literal("put"), Type.Literal("del")]),
	kind: StoreRecordKind,
	record: Type.Optional(Type.Union([RequestSchema, TaskSchema, SubtaskSchema, PendingItemSchema, LandingSchema])),
	id: Type.Optional(Type.String()),
});

/** One committed change: a batch of operations applied together, written after they succeed. */
export const StoreBatchSchema = Type.Object({
	v: Type.Integer(),
	ownerId: Type.String({ minLength: 1 }),
	seq: Type.Integer(),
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
