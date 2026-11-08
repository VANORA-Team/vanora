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

/** One-line-per-fact rendering for the operator; JSON stays available for scripts. */
export function formatStatus(report: StatusReport, format: "text" | "json" = "text"): string {
	if (format === "json") return JSON.stringify(report, null, 2);
	const lines = [`exit ${report.exitCode}`];
	const health = Object.entries(report.health).sort(([a], [b]) => a.localeCompare(b));
	lines.push(
		health.length ? `health: ${health.map(([name, state]) => `${name}=${state}`).join(" ")}` : "health: (none)",
	);
	for (const dead of report.dead) lines.push(`dead: ${dead.subtaskId} (silent ${Math.round(dead.silentMs / 1000)}s)`);
	for (const silent of report.silent) {
		lines.push(`silent: ${silent.subtaskId} ${Math.round(silent.silentMs / 1000)}s (attempt ${silent.attempt})`);
	}
	return `${lines.join("\n")}\n`;
}

import { mkdirSync, readFileSync, writeFileSync } from "node:fs";

/** File name a running process writes its status to, under the agent directory. */
export const STATUS_FILE = "status.json";

/** Persist a report so another process (the status command, a watchdog) can read it. */
export function writeStatusFile(directory: string, report: StatusReport): string {
	const path = `${directory.replace(/\/$/, "")}/${STATUS_FILE}`;
	// A status report is diagnostics: failing to write it must never break scheduling, and the
	// directory may not exist yet in a fresh agent home.
	try {
		mkdirSync(directory, { recursive: true });
		writeFileSync(path, formatStatus(report, "json"), "utf8");
	} catch {}
	return path;
}

/** Read a persisted report; undefined when the file is missing or unreadable. */
export function readStatusFile(directory: string): StatusReport | undefined {
	try {
		const parsed = JSON.parse(readFileSync(`${directory.replace(/\/$/, "")}/${STATUS_FILE}`, "utf8")) as StatusReport;
		return typeof parsed?.exitCode === "number" && typeof parsed.health === "object" ? parsed : undefined;
	} catch {
		return undefined;
	}
}
