/** Aggregated process status: the facts an operator or a watchdog needs, and its exit code contract. */
import type { HealthState } from "./health.ts";
import type { ProgressFacts } from "./progress.ts";

/** 0 healthy, 1 the runtime itself failed, 2 another part failed, 3 still starting. */
export type StatusExitCode = 0 | 1 | 2 | 3;

export interface StatusInput {
	health: Record<string, HealthState>;
	progress?: readonly ProgressFacts[];
}

export interface StatusReport {
	exitCode: StatusExitCode;
	health: Record<string, HealthState>;
	/** Subtasks whose agent session is gone; the orchestrator decides what to do next. */
	dead: { subtaskId: string; silentMs: number }[];
	/** Subtasks still alive, longest silence first. */
	silent: { subtaskId: string; silentMs: number; attempt: number }[];
}

export function buildStatus(input: StatusInput): StatusReport {
	const entries = Object.entries(input.health);
	const failing = entries.filter(([, state]) => state === "error").map(([name]) => name);
	const starting = entries.filter(([, state]) => state === "starting").length;
	const ready = entries.filter(([, state]) => state === "ready" || state === "paused").length;

	const exitCode: StatusExitCode = failing.includes("runtime")
		? 1
		: failing.length > 0
			? 2
			: starting > 0 && ready === 0
				? 3
				: 0;

	const progress = input.progress ?? [];
	return {
		exitCode,
		health: input.health,
		dead: progress
			.filter((facts) => !facts.alive)
			.map((facts) => ({ subtaskId: facts.subtaskId, silentMs: facts.silentMs })),
		silent: progress
			.filter((facts) => facts.alive && facts.silentMs > 0)
			.sort((a, b) => b.silentMs - a.silentMs)
			.map((facts) => ({ subtaskId: facts.subtaskId, silentMs: facts.silentMs, attempt: facts.attempt })),
	};
}
