/** The three layers of orchestration: request → task → subtask, with their rules. */

/** How many tasks may be unfinished at once; a sixth waits. */
export const TASK_LIMIT = 5;

export type RequestStatus = "open" | "done" | "abandoned";

/** A user message, split into one or more tasks. */
export interface Request {
	id: string;
	/** The user's own words. */
	text: string;
	createdAt: number;
	status: RequestStatus;
}

/** Task phases from wait to rest: queued tasks hold their place until a slot frees. */
export type TaskPhase =
	| "queued"
	| "drafting"
	| "awaiting_user"
	| "ready"
	| "active"
	| "integrating"
	| "done"
	| "abandoned";

/** What counts as done, fixed before work starts. */
export interface DoneItem {
	claim: string;
	check: "test" | "check" | "diff" | "manual";
	target?: string;
}

export interface Visual {
	claim: string;
	form: "ascii" | "wireframe" | "reference" | "text" | "sequence";
	sourceQuote: string;
	/**
	 * How the UI change is captured for confirmation; defaults to the project's confirmed declaration.
	 * `none` means the delivery carries a structured `VisualVerification` instead of a render.
	 */
	capture?: "tui" | "webui" | "screenshot" | "text" | "none";
	/** The draft the user confirms: ASCII, text or an HTML wireframe. */
	draft?: string;
	/** Where the harness wrote `draft`, relative to the repository: `.vanora/scratch/<session>/<task>/`. */
	draftPath?: string;
}

/** What a delivery says about a `capture: none` visual, since nothing can be rendered. */
export interface VisualVerification {
	/** What the code shows, each with the file and line it was read from. */
	facts: { text: string; file: string; line: number }[];
	/** What could not be checked; never empty. */
	unverified: string[];
	suggestion: "achieved" | "doubtful" | "not_achieved";
	rationale: string;
}

/** A prohibition from the user's own words: `quote` is verbatim from the request, `paths` what it forbids touching. */
export interface Prohibition {
	quote: string;
	/** Files, directories (`dir/`) or globs. */
	paths: string[];
}

/** A change a worker subtask made outside its bounds: another task's lease, or the user's explicit prohibition. */
export interface BoundViolation {
	at: number;
	criterion: "lease" | "prohibition";
	files: string[];
	/** The unfinished task whose lease holds the files (`lease`). */
	taskId?: string;
	/** The user's words the change violates (`prohibition`). */
	quote?: string;
}

/** A read-only subtask's command that wrote to the worktree; the harness reverted it. */
export interface ReadOnlyViolation {
	at: number;
	command: string;
	files: string[];
	/** False when a writer was live in the worktree, so the files were left as they were. */
	reverted?: boolean;
}

export interface Expectation {
	outcome: string;
	done: DoneItem[];
	/** Premises the agent filled in for the user; disclosed at delivery. */
	assumptions: string[];
	visuals?: Visual[];
}

/** One piece of work with its own expectation, lease and branches waiting to land. */
export interface Task {
	id: string;
	requestId: string;
	title: string;
	phase: TaskPhase;
	priority: number;
	/** When its expectation was confirmed; 0 while unconfirmed. */
	frozenAt: number;
	expectation?: Expectation;
	/** Files this task may write, one writer per file at a time. */
	lease: string[];
	/** The one worktree this task works in; subtasks default to it. */
	worktreeId?: string;
	landings: string[];
	/** Which `done[]` items are verified, by index; the delivery records them. */
	doneResults?: { index: number; passed: boolean; at: number; detail?: string }[];
	/**
	 * The task-level review: one reviewer subtask's verdict over the whole task against its frozen
	 * expectation. Delivery requires `passed`; any later worker or planner run, or an amendment,
	 * clears it until a reviewer reviews the new content again.
	 */
	review?: {
		verdict: "passed" | "issues_found" | "incomplete";
		subtaskId: string;
		assignmentId: string;
		at: number;
	};
	/** The lead assignment that runs this task; a restored session rebinds the lead through it. */
	leadAssignmentId?: string;
	/** The plan artifact a planner produced for this task; workers execute its steps. */
	plannerPath?: string;
	/** User-confirmed context that seeds the lead's startup packet. */
	context?: string[];
	/** Findings the root already gathered before creating the task, so the lead need not repeat them. */
	scoutFindings?: string[];
	/** When the task entered the queue waiting for a slot; absent once it starts. */
	queuedAt?: number;
	/** When the task reached done or abandoned. Done is final; an abandoned task that returns to drafting clears the stamp. */
	settledAt?: number;
	/** The task this one continues: a related new request. */
	parentTaskId?: string;
	/** Legacy: the task that replaced this one when amendments still abandoned them; no longer written. */
	supersededBy?: string;
	/** Legacy: the commit the task's worktree branched from; no longer written. */
	baseSha?: string;
	/** Explicit prohibitions from the user's request; a change touching their paths is out of bounds. */
	prohibitions?: Prohibition[];
	createdAt: number;
}

export type SubtaskState = "queued" | "running" | "succeeded" | "failed" | "cancelled" | "interrupted";

/** A branch waiting to land: checked on the current mainline, landing, or landed. */
export interface Landing {
	id: string;
	taskId: string;
	/** The worktree whose branch lands. */
	worktreeId: string;
	state: "checked" | "requested" | "rebased" | "merging" | "merged";
	/** When its check on the current mainline finished; 0 while unchecked. */
	checkedAt: number;
	/** When the user admitted it to the merge flow; a re-checked branch lands instead. */
	requestedAt?: number;
	/** The mainline commit the branch sits on: its fork point, then the mainline it was rebased onto. */
	baseSha?: string;
	/** The branch head the last check described; an unchanged head and mainline keep the check valid. */
	headSha?: string;
}

/** One execution of a task's work by a single agent session. */
export interface Subtask {
	id: string;
	taskId: string;
	role: "scout" | "planner" | "worker" | "reviewer";
	/** The plan step (worker) or reviewed subtask (reviewer) it acts on. */
	ref?: string;
	agentId?: string;
	/** The scheduler assignment that runs this subtask; survives a restart. */
	assignmentId?: string;
	worktreeId?: string;
	state: SubtaskState;
	attempt: number;
	/** Commands of a read-only role that changed the worktree; each was reverted. */
	violations?: ReadOnlyViolation[];
	/** Changes of a worker outside its bounds, found when it succeeded. */
	boundViolations?: BoundViolation[];
	/** The harness commit after the worker succeeded: its SHA, or why it failed. */
	commit?: { attempt: number; at: number; sha?: string; error?: string };
}

const TASK_TRANSITIONS: Readonly<Record<TaskPhase, readonly TaskPhase[]>> = {
	// A queued task is already frozen and enters ready once a slot frees, or falls out on cancel.
	queued: ["drafting", "ready", "abandoned"],
	// Confirming the expectation freezes a task into ready, or queues it when five slots are full.
	drafting: ["awaiting_user", "ready", "queued", "abandoned"],
	awaiting_user: ["drafting", "ready", "queued", "abandoned"],
	// An amendment sends a confirmed task back to drafting, started or not: the same task redrafts
	// its expectation with the same lead and branch. Only the user's cancel abandons a task.
	ready: ["drafting", "active", "abandoned"],
	active: ["integrating", "drafting", "abandoned"],
	integrating: ["done", "active", "drafting", "abandoned"],
	done: [],
	// A cancelled task the user takes back re-enters drafting and re-freezes through the user.
	abandoned: ["drafting"],
};

const SUBTASK_TRANSITIONS: Readonly<Record<SubtaskState, readonly SubtaskState[]>> = {
	// Assignment creation or startup can fail before the queued subtask ever begins running.
	queued: ["running", "failed", "cancelled"],
	running: ["succeeded", "failed", "cancelled", "interrupted"],
	succeeded: [],
	failed: [],
	cancelled: [],
	// A restart leaves the agent context alive in the scheduler; it can run, fail or be cancelled.
	interrupted: ["running", "failed", "cancelled"],
};

/** Whether a task may move from one phase to another. */
export function canMoveTask(from: TaskPhase, to: TaskPhase): boolean {
	return TASK_TRANSITIONS[from].includes(to);
}

/** Move a task, refusing a transition its phase does not allow. */
export function moveTask(task: Task, to: TaskPhase, now = Date.now()): Task {
	if (!canMoveTask(task.phase, to)) throw new Error(`A task cannot move from ${task.phase} to ${to}`);
	const unfreezing = to === "drafting" || to === "awaiting_user";
	const frozenAt = unfreezing ? 0 : (to === "ready" || to === "queued") && task.frozenAt === 0 ? now : task.frozenAt;
	const settledAt = to === "done" || to === "abandoned" ? now : undefined;
	const queuedAt = to === "queued" ? (task.queuedAt ?? now) : undefined;
	const next: Task = { ...task, phase: to, frozenAt };
	if (settledAt !== undefined) next.settledAt = settledAt;
	else delete next.settledAt;
	if (queuedAt !== undefined) next.queuedAt = queuedAt;
	else delete next.queuedAt;
	return next;
}

/** Whether a subtask may move from one state to another. */
export function canMoveSubtask(from: SubtaskState, to: SubtaskState): boolean {
	return SUBTASK_TRANSITIONS[from].includes(to);
}

export function moveSubtask(subtask: Subtask, to: SubtaskState): Subtask {
	if (!canMoveSubtask(subtask.state, to)) throw new Error(`A subtask cannot move from ${subtask.state} to ${to}`);
	return { ...subtask, state: to, attempt: to === "running" ? subtask.attempt + 1 : subtask.attempt };
}

const CHECK_KINDS: ReadonlySet<string> = new Set(["test", "check", "diff", "manual"]);

/** Everything wrong with an expectation, as human-readable problems. */
export function expectationProblems(expectation: Expectation): string[] {
	const problems: string[] = [];
	if (!expectation.outcome.trim()) problems.push("outcome is empty");
	if (expectation.done.length === 0) problems.push("done is empty");
	expectation.done.forEach((item, index) => {
		if (!item.claim.trim()) problems.push(`done[${index}] has no claim`);
		if (!CHECK_KINDS.has(item.check)) problems.push(`done[${index}] has an unknown check: ${String(item.check)}`);
	});
	if (expectation.assumptions.length === 0) problems.push("assumptions is empty; write the premises you filled in");
	return problems;
}

/** Tasks that have not finished: what the limit counts. */
export function unfinished(tasks: readonly Task[]): Task[] {
	return tasks.filter((task) => task.phase !== "done" && task.phase !== "abandoned");
}

/**
 * Tasks occupying a concurrency slot: only confirmed work (`ready`, `active`, `integrating`) counts.
 * Expectation alignment (`drafting`, `awaiting_user`) and `queued` tasks never take a slot.
 */
export function inFlight(tasks: readonly Task[]): Task[] {
	return unfinished(tasks).filter(
		(task) => task.phase === "ready" || task.phase === "active" || task.phase === "integrating",
	);
}

/** Whether one more task may run now; a sixth waits in the queue. */
export function admitsTask(tasks: readonly Task[]): { admitted: boolean; reason?: string } {
	const running = inFlight(tasks);
	return running.length < TASK_LIMIT
		? { admitted: true }
		: { admitted: false, reason: `${TASK_LIMIT} tasks are already in flight` };
}

/** Waiting order: higher priority first, then the task that queued earlier. */
export function queueOrder(tasks: readonly Task[]): Task[] {
	return [...tasks].sort(
		(a, b) =>
			b.priority - a.priority ||
			(a.queuedAt ?? a.createdAt) - (b.queuedAt ?? b.createdAt) ||
			a.createdAt - b.createdAt,
	);
}

export type PendingCategory = "acceptance" | "plan";

/** What the answer decides; the orchestrator routes a answered item by this. */
export type PendingKind = "expectation" | "question" | "plan" | "delivery" | "blocked";

/** Answers that mean “the user confirmed”: they freeze an expectation and approve a delivery. */
export const CONFIRM_ANSWERS: ReadonlySet<string> = new Set([
	"确认",
	"confirm",
	"confirmed",
	"yes",
	"y",
	"是",
	"ok",
	"同意",
	"批准",
]);

/** One answer the user can pick; `effect` says what picking it does, `branch` names a pre-built variant. */
export interface PendingOption {
	id: string;
	label: string;
	effect?: string;
	branch?: string;
}

/** A question that waits for the user; the orchestrator never blocks on it. */
export interface PendingItem {
	id: string;
	taskId?: string;
	category: PendingCategory;
	kind?: PendingKind;
	question: string;
	options: PendingOption[];
	blocking: "global" | "task" | "none";
	/** What this answer gates, in the user's words, e.g. ["开工"] or ["合入主线"]. */
	blocksWhat?: string[];
	createdAt: number;
	answer?: string;
	answeredAt?: number;
}

/** Pending items in display order: cross-task first, then by waiting time. */
export function pendingOrder(items: readonly PendingItem[]): PendingItem[] {
	const rank = { global: 0, task: 1, none: 2 } as const;
	return [...items]
		.filter((item) => item.answer === undefined)
		.sort((a, b) => rank[a.blocking] - rank[b.blocking] || a.createdAt - b.createdAt);
}
