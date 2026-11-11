/**
 * Watches running assignments and the orchestration around them. It reports facts and never judges
 * a silence by a threshold: a dead child session is rerun (tier 1), a running one that made no
 * progress across a whole scan, or is stuck in model retries, is one fact to the root (tier 2), and
 * the same anomaly seen again with nothing handled in between goes to the human (tier 3).
 */
import type { ProgressActionKind, ProgressFacts, ProgressTracker } from "./progress.ts";
import type { SessionHost } from "./session-host.ts";
import { formatDuration } from "./status.ts";
import type { Assignment } from "./task-scheduler.ts";
import type { TaskStore } from "./task-store.ts";
import type { Subtask } from "./task-tree.ts";

export interface HealthFact {
	kind: "silent" | "retry" | "dead" | "integration" | "pending" | "leak";
	/** subtaskId, landingId, worktree name (never its id), or "pending". */
	subject: string;
	taskId?: string;
	/** Last action, elapsed time, retry attempt and error, and the like; human-readable. */
	detail: string;
	/** Epoch ms the condition started. */
	since: number;
	/** Epoch ms the fact was sampled. */
	collectedAt: number;
	/** Where the fact comes from, e.g. "progress", "host", "merge-queue", "task-store", "worktree-manager". */
	source: string;
}

/** The scheduler surface the supervisor reads; the real `TaskScheduler` satisfies it structurally. */
export interface SupervisorScheduler {
	list(): Assignment[];
	progress: ProgressTracker;
	host: Pick<SessionHost, "inspect">;
}

export interface SupervisorOptions {
	store: TaskStore;
	/** Reached lazily; the orchestrator wires the same `getScheduler` accessor it uses elsewhere. */
	scheduler: () => SupervisorScheduler;
	/** Tier 2: one fact to the root; starts a hidden root turn. */
	notifyRoot: (text: string) => Promise<unknown>;
	/**
	 * Tier 3 raised or withdrew a pending item for the human. The item itself is the one notice: the
	 * attention rule notifies it and retracts it; this only tells the UI the window changed.
	 */
	onPendingChanged?: () => void;
	/** Tier 1: run the same subtask again with a new agent, keeping the worktree's code. */
	rerunSubtask: (subtaskId: string, reason: string) => Promise<unknown>;
	/** Registered worktrees, for the leak scan. */
	listWorktrees?: () => Promise<{ id: string; name?: string; path: string }[]>;
	now?: () => number;
	scanIntervalMs?: number;
}

export interface Supervisor {
	facts(): HealthFact[];
	dispose(): void;
}

const DEFAULT_SCAN_INTERVAL_MS = 5 * 60_000;

/** Landing states where a branch is inside the merge flow and waits on the harness or the user. */
const WAITING_LANDING_STATES: readonly string[] = ["requested", "rebased", "merging"];

/** Assignment statuses that still own a worktree. */
const LIVE_ASSIGNMENT_STATUSES: readonly Assignment["status"][] = ["created", "queued", "running"];

type AnomalyKind = "silent" | "retry" | "dead";

/** One episode of an anomaly on a running assignment; it ends when the condition goes or is handled. */
interface Anomaly {
	kind: AnomalyKind;
	subject: string;
	taskId?: string;
	detail: string;
	since: number;
	/** What would change if anyone handled it: the attempt, its state, a note sent, progress made. */
	signature: string;
	escalated: boolean;
	/** An open tool call is the attempt working, not stalling: reported as a fact, never escalated. */
	toolOpen?: boolean;
	/** The pending item tier 3 raised; withdrawn when the episode ends. */
	pendingId?: string;
}

const ACTION_LABELS: Record<ProgressActionKind, string> = {
	start: "attempt started",
	message: "model reply finished",
	tool_start: "tool started",
	tool_end: "tool finished",
	retry_start: "model retry started",
	retry_end: "model retry ended",
};

function describeProgress(progress: ProgressFacts, at: number): string {
	const retry = progress.retry.inRetry
		? `; stuck in model retry (attempt ${progress.retry.attempt}${progress.retry.lastError ? `: ${progress.retry.lastError}` : ""})`
		: "; not retrying the model";
	if (progress.openTool)
		return `last action: tool ${progress.openTool.toolName} running for ${formatDuration(at - progress.openTool.since)}${retry}`;
	const action = progress.lastAction;
	const label = `${ACTION_LABELS[action.kind]}${action.toolName ? ` (${action.toolName})` : ""}`;
	return `last action: ${label} ${formatDuration(at - action.at)} ago; no progress for ${formatDuration(at - progress.lastProgressAt)}${retry}`;
}

export function createSupervisor(options: SupervisorOptions): Supervisor {
	const { store, scheduler, notifyRoot, onPendingChanged, rerunSubtask, listWorktrees } = options;
	const now = options.now ?? (() => Date.now());
	const scanIntervalMs = options.scanIntervalMs ?? DEFAULT_SCAN_INTERVAL_MS;
	/** Open episodes by `kind:subject`. */
	const anomalies = new Map<string, Anomaly>();
	/** Tier 1 reruns already requested, by `subtaskId:attempt`. */
	const reran = new Set<string>();
	/** Subtasks whose last rerun has not made progress yet; a second death goes to the human instead. */
	const rerunPending = new Set<string>();
	/** Registered worktrees as of the last scan, and when each was first seen without an owner. */
	let worktrees: { id: string; name?: string; path: string }[] = [];
	const unownedSince = new Map<string, number>();
	let lastScanAt = now();
	let disposed = false;

	const ownerOf = (assignment: Assignment): { subtask?: Subtask; taskId?: string; subject: string } => {
		const subtask = store.subtaskByAssignment(assignment.id);
		if (subtask) return { subtask, taskId: subtask.taskId, subject: subtask.id };
		const lead = assignment.request.role === "lead" ? store.taskByLeadAssignment(assignment.id) : undefined;
		return { ...(lead ? { taskId: lead.id } : {}), subject: assignment.id };
	};

	/** Why a running assignment's child session can no longer be executing it, or undefined while it can. */
	const deathOf = (assignment: Assignment, progress: ProgressFacts | undefined): string | undefined => {
		// Without an agent the attempt is still creating its session; that is startup, not death.
		if (!assignment.agentId) return undefined;
		let execution: string;
		try {
			const info = scheduler().host.inspect(assignment.agentId);
			if (info.closed) return "its child session was closed";
			execution = info.execution;
		} catch (error) {
			return `its child session is gone (${error instanceof Error ? error.message : String(error)})`;
		}
		if (progress && !progress.alive) return "its child session was closed";
		// The scheduler records the outcome in the same microtask chain that settles the host, so a
		// scan never sees a finished run whose assignment still says running unless that record was lost.
		return execution === "running" ? undefined : `its child session is ${execution} while the assignment is running`;
	};

	/** Tier 3: one pending item for the human; the attention rule turns it into the one notice. */
	const escalate = (anomaly: Anomaly): void => {
		anomaly.escalated = true;
		const task = anomaly.taskId ? store.allTasks().find((candidate) => candidate.id === anomaly.taskId) : undefined;
		const where = task ? `任务「${task.title}」的` : "";
		const kindLabel = anomaly.kind === "dead" ? "会话已死" : anomaly.kind === "retry" ? "卡在模型重试" : "无进展";
		const question = `${where}子任务 ${anomaly.subject}（${kindLabel}）连续两次未处置：${anomaly.detail}。需要你决定如何处理。`;
		const known = store.openPending().find((item) => item.kind === "blocked" && item.question === question);
		if (known) {
			anomaly.pendingId = known.id;
			return;
		}
		const item = {
			category: "acceptance" as const,
			kind: "blocked" as const,
			question,
			options: [],
			blocking: "global" as const,
			blocksWhat: [task ? `任务「${task.title}」的进展` : `子任务 ${anomaly.subject} 的进展`],
		};
		try {
			anomaly.pendingId = store.addPending({ ...(anomaly.taskId ? { taskId: anomaly.taskId } : {}), ...item }).id;
		} catch {
			// The task already waits on a different question; the decision still reaches the window, unscoped.
			anomaly.pendingId = store.addPending(item).id;
		}
		onPendingChanged?.();
	};

	/** The episode ended: its pending item no longer needs the human. */
	const withdraw = (anomaly: Anomaly): void => {
		if (!anomaly.pendingId) return;
		if (store.openPending().some((item) => item.id === anomaly.pendingId)) {
			store.answerPending(anomaly.pendingId, "resolved");
			onPendingChanged?.();
		}
	};

	/** Tier 1 for a dead attempt: rerun a subtask once per attempt, report a lead or a plain assignment to the root. */
	const handleDeath = (anomaly: Anomaly, assignment: Assignment, subtask: Subtask | undefined): void => {
		if (!subtask) {
			void notifyRoot(
				`Fact (supervisor): ${assignment.request.role} assignment ${assignment.id}${anomaly.taskId ? ` of task ${anomaly.taskId}` : ""} is running but ${anomaly.detail}. It was not rerun; decide whether to resume it.`,
			).catch(() => undefined);
			return;
		}
		const key = `${subtask.id}:${subtask.attempt}`;
		if (reran.has(key)) return;
		if (rerunPending.has(subtask.id)) {
			// The previous rerun died before making any progress: rerunning again would loop.
			escalate(anomaly);
			return;
		}
		reran.add(key);
		rerunPending.add(subtask.id);
		void rerunSubtask(subtask.id, `The previous attempt's session died: ${anomaly.detail}.`)
			.catch((error: unknown) =>
				notifyRoot(
					`Fact (supervisor): ${assignment.request.role} subtask ${subtask.id}${anomaly.taskId ? ` of task ${anomaly.taskId}` : ""} is running but ${anomaly.detail}. Rerunning it with a new agent failed: ${error instanceof Error ? error.message : String(error)}. It is still bound to the dead attempt; decide whether to stop or resume it.`,
				),
			)
			.catch(() => undefined);
	};

	const scan = async (): Promise<void> => {
		const at = now();
		const previousScanAt = lastScanAt;
		lastScanAt = at;
		let assignments: Assignment[];
		let progressOf: (id: string) => ProgressFacts | undefined;
		try {
			assignments = scheduler().list();
			const tracker = scheduler().progress;
			progressOf = (id) => tracker.facts(id, at);
		} catch {
			// A scan over a disposed scheduler races disposal; it only skips this tick.
			return;
		}
		const seen = new Set<string>();
		for (const assignment of assignments) {
			if (assignment.status !== "running") continue;
			try {
				inspectAssignment(assignment, at, previousScanAt, progressOf(assignment.id), seen);
			} catch {
				// One assignment whose facts cannot be read (a store or listener throwing) does not stop
				// the scan of the others; it is sampled again next tick.
			}
		}
		// An episode ends when its condition is gone: progress resumed, or the attempt stopped or changed.
		for (const [key, anomaly] of anomalies) {
			if (seen.has(key)) continue;
			anomalies.delete(key);
			try {
				withdraw(anomaly);
			} catch {
				// The item is gone from the store already; nothing to withdraw.
			}
		}
		if (listWorktrees) {
			try {
				worktrees = await listWorktrees();
			} catch {
				// A failed listing keeps the previous one; the leak facts stay as last sampled.
			}
		}
	};

	const inspectAssignment = (
		assignment: Assignment,
		at: number,
		previousScanAt: number,
		progress: ProgressFacts | undefined,
		seen: Set<string>,
	): void => {
		const { subtask, taskId, subject } = ownerOf(assignment);
		if (subtask && progress && progress.lastProgressAt > progress.startedAt) rerunPending.delete(subtask.id);
		const death = deathOf(assignment, progress);
		const notes = assignment.inbox?.at(-1)?.seq ?? 0;
		const candidate: Omit<Anomaly, "escalated"> | undefined = death
			? {
					kind: "dead",
					subject,
					...(taskId ? { taskId } : {}),
					detail: death,
					since: progress?.lastProgressAt ?? at,
					signature: `${assignment.id}:${assignment.attempt}`,
				}
			: progress?.retry.inRetry
				? {
						kind: "retry",
						subject,
						...(taskId ? { taskId } : {}),
						detail: describeProgress(progress, at),
						since: progress.retry.since ?? progress.lastAction.at,
						signature: `${assignment.id}:${assignment.attempt}:${subtask?.state}:${notes}:${progress.retry.since}`,
					}
				: progress && progress.lastProgressAt <= previousScanAt
					? {
							kind: "silent",
							subject,
							...(taskId ? { taskId } : {}),
							detail: describeProgress(progress, at),
							since: progress.lastProgressAt,
							signature: `${assignment.id}:${assignment.attempt}:${subtask?.state}:${notes}:${progress.lastProgressAt}`,
							...(progress.openTool ? { toolOpen: true } : {}),
						}
					: undefined;
		if (!candidate) return;
		const key = `${candidate.kind}:${candidate.subject}`;
		seen.add(key);
		const existing = anomalies.get(key);
		if (existing && existing.signature === candidate.signature) {
			// Seen again with nothing handled in between: the second unhandled occurrence reaches the
			// human, unless a tool call is still open: that is the attempt working, only ever a fact.
			existing.detail = candidate.detail;
			if (!existing.escalated && !candidate.toolOpen) escalate(existing);
			return;
		}
		// Something was handled in between: the old episode ended and a new one starts.
		if (existing) withdraw(existing);
		const anomaly: Anomaly = { ...candidate, escalated: false };
		anomalies.set(key, anomaly);
		if (anomaly.kind === "dead") {
			handleDeath(anomaly, assignment, subtask);
			return;
		}
		const state =
			anomaly.kind === "retry"
				? "stuck in model retries"
				: anomaly.toolOpen
					? "inside one tool call since the previous scan"
					: "made no progress since the previous scan";
		void notifyRoot(
			`Fact (supervisor): ${assignment.request.role} ${subtask ? "subtask" : "assignment"} ${subject}${taskId ? ` of task ${taskId}` : ""} is alive but ${state} — ${anomaly.detail}. You decide whether to act.`,
		).catch(() => undefined);
	};

	const worktreeFacts = (at: number): HealthFact[] => {
		const owned = new Set<string>();
		for (const task of store.unfinishedTasks()) {
			if (task.worktreeId) owned.add(task.worktreeId);
			for (const subtask of store.subtasksOf(task.id)) if (subtask.worktreeId) owned.add(subtask.worktreeId);
		}
		try {
			for (const assignment of scheduler().list())
				if (assignment.worktreeId && LIVE_ASSIGNMENT_STATUSES.includes(assignment.status))
					owned.add(assignment.worktreeId);
		} catch {
			// A disposed scheduler owns nothing.
		}
		const facts: HealthFact[] = [];
		const current = new Set<string>();
		for (const worktree of worktrees) {
			if (worktree.id === "root" || owned.has(worktree.id)) continue;
			current.add(worktree.id);
			const since = unownedSince.get(worktree.id) ?? at;
			unownedSince.set(worktree.id, since);
			const name = worktree.name ?? worktree.path;
			facts.push({
				kind: "leak",
				subject: name,
				detail: `worktree "${name}" at ${worktree.path} is not owned by any unfinished task`,
				since,
				collectedAt: at,
				source: "worktree-manager",
			});
		}
		for (const id of unownedSince.keys()) if (!current.has(id)) unownedSince.delete(id);
		return facts;
	};

	const facts = (): HealthFact[] => {
		const at = now();
		const result: HealthFact[] = [];
		try {
			const tracker = scheduler().progress;
			for (const assignment of scheduler().list()) {
				if (assignment.status !== "running") continue;
				const { taskId, subject } = ownerOf(assignment);
				const progress = tracker.facts(assignment.id, at);
				const death = deathOf(assignment, progress);
				const base = { subject, ...(taskId ? { taskId } : {}), collectedAt: at };
				if (death) {
					result.push({
						...base,
						kind: "dead",
						detail: death,
						since: progress?.lastProgressAt ?? at,
						source: "host",
					});
				} else if (progress?.retry.inRetry) {
					result.push({
						...base,
						kind: "retry",
						detail: describeProgress(progress, at),
						since: progress.retry.since ?? progress.lastAction.at,
						source: "progress",
					});
				} else if (progress && anomalies.has(`silent:${subject}`)) {
					result.push({
						...base,
						kind: "silent",
						detail: describeProgress(progress, at),
						since: progress.lastProgressAt,
						source: "progress",
					});
				}
			}
		} catch {
			// A disposed scheduler has no running assignments to report.
		}
		for (const landing of store.listLandings()) {
			if (!WAITING_LANDING_STATES.includes(landing.state)) continue;
			const since = landing.requestedAt ?? landing.checkedAt;
			const task = store.allTasks().find((candidate) => candidate.id === landing.taskId);
			result.push({
				kind: "integration",
				subject: landing.id,
				taskId: landing.taskId,
				detail: `landing of task "${task?.title ?? landing.taskId}" is ${landing.state} for ${formatDuration(at - since)}`,
				since,
				collectedAt: at,
				source: "merge-queue",
			});
		}
		const open = store.openPending();
		if (open.length > 0) {
			const oldest = Math.min(...open.map((item) => item.createdAt));
			result.push({
				kind: "pending",
				subject: "pending",
				detail: `${open.length} decision${open.length === 1 ? "" : "s"} waiting on the user, oldest for ${formatDuration(at - oldest)}`,
				since: oldest,
				collectedAt: at,
				source: "task-store",
			});
		}
		result.push(...worktreeFacts(at));
		return result;
	};

	const timer = setInterval(() => {
		// Every failure inside a scan is caught there; this keeps an unexpected one from becoming an unhandled rejection.
		if (!disposed) void scan().catch(() => undefined);
	}, scanIntervalMs);
	timer.unref?.();
	// The first leak sample need not wait a whole interval.
	if (listWorktrees)
		void listWorktrees()
			.then((listed) => {
				if (!disposed) worktrees = listed;
			})
			.catch(() => undefined);
	return {
		facts,
		dispose: () => {
			disposed = true;
			clearInterval(timer);
			anomalies.clear();
			reran.clear();
			rerunPending.clear();
			unownedSince.clear();
		},
	};
}
