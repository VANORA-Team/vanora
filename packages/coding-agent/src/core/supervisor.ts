/** Watches live assignments: a lost thread steers its lead, a silent one pings the root, unhandled reports climb to the user. */
import type { ProgressTracker } from "./progress.ts";
import type { Assignment, TaskSchedulerEvent } from "./task-scheduler.ts";
import type { TaskStore } from "./task-store.ts";

/**
 * The scheduler surface the supervisor consumes; the real `TaskScheduler` satisfies it
 * structurally, and tests supply a narrow stand-in with the same shape.
 */
export interface SupervisorScheduler {
	subscribe(listener: (event: TaskSchedulerEvent) => void): () => void;
	list(): Assignment[];
	progress: ProgressTracker;
	sendAssignment(
		id: string,
		message: string | undefined,
		signal: AbortSignal | undefined,
		mode: "steer" | "queue",
	): Promise<Assignment>;
}

export interface SupervisorOptions {
	store: TaskStore;
	/** Reached lazily; the orchestrator wires the same `getScheduler` accessor it uses elsewhere. */
	scheduler: () => SupervisorScheduler;
	/** Steers the root user's session; the wiring binds this to `AgentSession.steer`. */
	steerRoot: (text: string) => Promise<unknown>;
	/** How many milliseconds a running subtask may stay silent before the root is pinged. */
	stallMs: () => number;
	/** Injectable clock and cadence for tests. */
	now?: () => number;
	scanIntervalMs?: number;
}

export interface Supervisor {
	dispose(): void;
}

const DEFAULT_SCAN_INTERVAL_MS = 60_000;

/** Upstream statuses a report can aim at: a dead lead leaves nothing left to steer. */
const UNSTEERABLE_UPSTREAM: readonly Assignment["status"][] = [
	"completed",
	"failed",
	"cancelled",
	"interrupted",
	"stalled",
];

export function createSupervisor(options: SupervisorOptions): Supervisor {
	const { store, scheduler, steerRoot, stallMs } = options;
	const now = options.now ?? (() => Date.now());
	const scanIntervalMs = options.scanIntervalMs ?? DEFAULT_SCAN_INTERVAL_MS;
	/** Tier 1: a session death steers the lead once per (subtask, attempt); a retry re-arms it. */
	const deadSteered = new Set<string>();
	/** Tier 2: silence episodes already steered at the root, cleared by the next save. */
	const silentPinged = new Set<string>();
	/** Tier 3: consecutive unanswered count per subtask, reset by anything handled for it. */
	const unanswered = new Map<string, number>();

	/** A failed non-lead assignment means its thread is gone; the lead reviews and re-runs or re-dispatches. `interrupted` and `stalled` statuses are resumable by design, so only `failed` counts as death. */
	const reportDead = (assignment: Assignment): void => {
		if (assignment.request.role === "lead") return;
		const subtask = store.subtaskByAssignment(assignment.id);
		if (!subtask) return;
		const task = store.requireTask(subtask.taskId);
		if (!task.leadAssignmentId || task.leadAssignmentId === assignment.id) return;
		const key = `${subtask.id}:${assignment.attempt}`;
		if (deadSteered.has(key)) return;
		const upstream = scheduler()
			.list()
			.find((candidate) => candidate.id === task.leadAssignmentId);
		if (!upstream || UNSTEERABLE_UPSTREAM.includes(upstream.status)) return;
		deadSteered.add(key);
		const reason = assignment.error ?? "no error recorded";
		void scheduler()
			.sendAssignment(
				task.leadAssignmentId,
				`Assignment ${assignment.id} running subtask ${subtask.id} (task "${task.title}") lost its session on attempt ${assignment.attempt}: ${reason}. Review the subtask's state, then resume it or re-dispatch.`,
				undefined,
				"steer",
			)
			.catch(() => undefined);
	};

	const scan = (): void => {
		try {
			const limit = stallMs();
			for (const assignment of scheduler().list()) {
				if (assignment.status !== "running" || assignment.request.role === "lead") continue;
				const facts = scheduler().progress.facts(assignment.id, now());
				if (!facts || !facts.alive || facts.silentMs <= limit) continue;
				if (silentPinged.has(assignment.id)) continue;
				silentPinged.add(assignment.id);
				const subtaskId = store.subtaskByAssignment(assignment.id)?.id ?? assignment.id;
				void steerRoot(
					`Running subtask ${subtaskId} (assignment ${assignment.id}) has made no observable progress for ${Math.round(facts.silentMs / 60_000)} minutes. You can steer it with a note or check what it is doing.`,
				).catch(() => undefined);
			}
		} catch {
			// A scan over a disposed scheduler races disposal; it only skips this tick.
		}
	};

	const onMessage = (from: string, to: string): void => {
		// A note back to the child shows the report was read; anything else leaves silence intact.
		const target = store.subtaskByAgent(to);
		if (target) {
			unanswered.delete(target.id);
			return;
		}
		const subtask = store.subtaskByAgent(from);
		if (!subtask) return;
		const count = (unanswered.get(subtask.id) ?? 0) + 1;
		unanswered.set(subtask.id, count);
		if (count < 2) return;
		const question = `子任务 ${subtask.id} 连续两次报告未获处理；需要用户决定如何跟进。`;
		const open = store
			.openPending()
			.some((item) => item.kind === "blocked" && item.blocking === "global" && item.question === question);
		if (!open) {
			store.addPending({
				...(subtask.taskId ? { taskId: subtask.taskId } : {}),
				category: "acceptance",
				kind: "blocked",
				question,
				options: [],
				blocking: "global",
			});
		}
		unanswered.set(subtask.id, 0);
	};

	const onTask = (assignment: Assignment): void => {
		// Any save ends a silence episode and counts an open exchange answered.
		silentPinged.delete(assignment.id);
		const subtask = store.subtaskByAssignment(assignment.id);
		if (subtask) unanswered.delete(subtask.id);
		if (assignment.status === "failed") reportDead(assignment);
	};

	const unsubscribe = scheduler().subscribe((event) => {
		if (event.type === "task") onTask(event.task);
		else if (event.type === "message") onMessage(event.from, event.to);
	});
	const timer = setInterval(scan, scanIntervalMs);
	timer.unref?.();
	return {
		dispose: () => {
			clearInterval(timer);
			unsubscribe();
			deadSteered.clear();
			silentPinged.clear();
			unanswered.clear();
		},
	};
}
