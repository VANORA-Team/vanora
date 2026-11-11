/** Process status: what an operator or a watchdog needs to know, persisted per session, and its exit code contract. */
import { mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { HealthState } from "./health.ts";
import type { HealthFact } from "./supervisor.ts";

/** 0 healthy, 1 the process or its runtime failed, 2 another part failed, 3 waiting for setup (no model or credentials). */
export type StatusExitCode = 0 | 1 | 2 | 3;

/** How often a running session rewrites its status file even when nothing changed. */
export const STATUS_HEARTBEAT_MS = 60_000;

/** Directory under the agent directory holding one status file per live session. */
export const STATUS_DIR = "status";

export interface StatusInput {
	health: Record<string, HealthState>;
	/** No model is selected, or the selected model's provider has no credentials. */
	awaitingSetup: boolean;
	facts?: readonly HealthFact[];
}

export interface StatusReport {
	exitCode: StatusExitCode;
	pid: number;
	sessionId: string;
	/** Epoch ms this report was written. */
	writtenAt: number;
	/** The writer's heartbeat cadence; a report older than a few heartbeats is stale. */
	heartbeatMs: number;
	health: Record<string, HealthState>;
	awaitingSetup: boolean;
	/** Where something is stuck: silent, retrying or dead subtasks, waiting landings, pending backlog, leaks. */
	facts: HealthFact[];
}

export function statusExitCode(input: StatusInput): StatusExitCode {
	const failing = Object.entries(input.health)
		.filter(([, state]) => state === "error")
		.map(([name]) => name);
	if (failing.includes("runtime")) return 1;
	if (failing.length > 0) return 2;
	return input.awaitingSetup ? 3 : 0;
}

export function buildStatus(
	input: StatusInput,
	writer: { pid: number; sessionId: string; now: number; heartbeatMs?: number },
): StatusReport {
	return {
		exitCode: statusExitCode(input),
		pid: writer.pid,
		sessionId: writer.sessionId,
		writtenAt: writer.now,
		heartbeatMs: writer.heartbeatMs ?? STATUS_HEARTBEAT_MS,
		health: { ...input.health },
		awaitingSetup: input.awaitingSetup,
		facts: [...(input.facts ?? [])],
	};
}

function statusDirectory(agentDir: string): string {
	return join(agentDir, STATUS_DIR);
}

/** Persist a session's report so another process (the status command, a watchdog) can read it. */
export function writeStatusFile(agentDir: string, report: StatusReport): string {
	const path = join(statusDirectory(agentDir), `${report.sessionId}.json`);
	// A status report is diagnostics: failing to write it must never break scheduling, and the
	// directory may not exist yet in a fresh agent home.
	try {
		mkdirSync(statusDirectory(agentDir), { recursive: true });
		writeFileSync(path, JSON.stringify(report, null, 2), "utf8");
	} catch {}
	return path;
}

/** A clean shutdown takes its report away, so only live or crashed sessions leave one behind. */
export function removeStatusFile(agentDir: string, sessionId: string): void {
	try {
		rmSync(join(statusDirectory(agentDir), `${sessionId}.json`), { force: true });
	} catch {}
}

function isStatusReport(value: unknown): value is StatusReport {
	if (typeof value !== "object" || value === null) return false;
	const report = value as Partial<StatusReport>;
	return (
		typeof report.exitCode === "number" &&
		typeof report.pid === "number" &&
		typeof report.sessionId === "string" &&
		typeof report.writtenAt === "number" &&
		typeof report.heartbeatMs === "number" &&
		typeof report.health === "object" &&
		report.health !== null &&
		typeof report.awaitingSetup === "boolean" &&
		Array.isArray(report.facts)
	);
}

export interface StatusFile {
	path: string;
	/** Undefined when the file could not be parsed as a report. */
	report?: StatusReport;
}

/** Every session report under the agent directory, unreadable files included so they can be reported. */
export function readStatusFiles(agentDir: string): StatusFile[] {
	let names: string[];
	try {
		names = readdirSync(statusDirectory(agentDir)).filter((name) => name.endsWith(".json"));
	} catch {
		return [];
	}
	return names.sort().map((name) => {
		const path = join(statusDirectory(agentDir), name);
		try {
			const parsed: unknown = JSON.parse(readFileSync(path, "utf8"));
			return isStatusReport(parsed) ? { path, report: parsed } : { path };
		} catch {
			return { path };
		}
	});
}

/** One evaluated session: the code its report claims, or 1 when its writer is gone or silent. */
export interface SessionStatus {
	path: string;
	exitCode: StatusExitCode;
	/** Why the report's own code was overridden: unreadable, the process is gone, or the heartbeat stopped. */
	problem?: string;
	report?: StatusReport;
}

export interface AggregateStatus {
	exitCode: StatusExitCode;
	/** Sessions whose writer is running (or whose file cannot be read); these decide the exit code. */
	sessions: SessionStatus[];
	/** Reports left by processes that are gone (a crash or kill skipped the clean removal); safe to delete. */
	stale: SessionStatus[];
}

/** A report is stale once this many heartbeats passed without a rewrite. */
const STALE_HEARTBEATS = 3;

/** Worst first: a broken process outranks a broken part, which outranks waiting for setup. */
const SEVERITY: readonly StatusExitCode[] = [1, 2, 3, 0];

export function evaluateStatus(
	files: readonly StatusFile[],
	options: { now: number; isAlive: (pid: number) => boolean },
): AggregateStatus {
	const sessions: SessionStatus[] = [];
	const stale: SessionStatus[] = [];
	for (const file of files) {
		const report = file.report;
		if (!report) {
			sessions.push({ path: file.path, exitCode: 1, problem: "unreadable status file" });
			continue;
		}
		// A dead writer's report says nothing about the processes still running.
		if (!options.isAlive(report.pid)) {
			stale.push({ path: file.path, exitCode: 1, problem: `process ${report.pid} is not running`, report });
			continue;
		}
		const age = options.now - report.writtenAt;
		if (age > report.heartbeatMs * STALE_HEARTBEATS) {
			sessions.push({ path: file.path, exitCode: 1, problem: `heartbeat stale for ${formatDuration(age)}`, report });
			continue;
		}
		sessions.push({ path: file.path, exitCode: report.exitCode, report });
	}
	// No live session reporting means no live process to be healthy.
	if (sessions.length === 0) return { exitCode: 1, sessions, stale };
	const exitCode = SEVERITY.find((code) => sessions.some((session) => session.exitCode === code)) ?? 0;
	return { exitCode, sessions, stale };
}

/** Whether a process with this pid exists; a pid owned by another user still counts as running. */
export function isProcessAlive(pid: number): boolean {
	try {
		process.kill(pid, 0);
		return true;
	} catch (error) {
		return (error as NodeJS.ErrnoException).code === "EPERM";
	}
}

export function formatDuration(ms: number): string {
	const seconds = Math.max(0, Math.round(ms / 1000));
	if (seconds < 60) return `${seconds}s`;
	const minutes = Math.floor(seconds / 60);
	if (minutes < 60) return `${minutes}m${seconds % 60 ? `${seconds % 60}s` : ""}`;
	const hours = Math.floor(minutes / 60);
	return `${hours}h${minutes % 60 ? `${minutes % 60}m` : ""}`;
}

/** Lines for the operator: the verdict, then per session its health and where anything is stuck; JSON stays available for scripts. */
export function formatStatus(status: AggregateStatus, format: "text" | "json" = "text", now = Date.now()): string {
	if (format === "json") return `${JSON.stringify(status, null, 2)}\n`;
	const lines = [`exit ${status.exitCode}`];
	if (status.sessions.length === 0) lines.push("no live process reports status");
	for (const session of status.sessions) {
		const report = session.report;
		lines.push(
			`session ${report?.sessionId ?? session.path}${report ? ` (pid ${report.pid})` : ""}: exit ${session.exitCode}${session.problem ? ` — ${session.problem}` : ""}`,
		);
		if (!report) continue;
		const health = Object.entries(report.health).sort(([a], [b]) => a.localeCompare(b));
		lines.push(
			health.length
				? `  health: ${health.map(([name, state]) => `${name}=${state}`).join(" ")}`
				: "  health: (none)",
		);
		if (report.awaitingSetup) lines.push("  setup: no model or credentials configured");
		if (report.facts.length === 0) lines.push("  stuck: nothing");
		for (const fact of report.facts) {
			lines.push(
				`  stuck? ${fact.kind} ${fact.subject}${fact.taskId ? ` (task ${fact.taskId})` : ""}: ${fact.detail} — since ${formatDuration(now - fact.since)} ago, ${fact.source}`,
			);
		}
	}
	for (const session of status.stale)
		lines.push(
			`stale report ${session.path}${session.report ? ` (session ${session.report.sessionId})` : ""}: ${session.problem}; safe to delete`,
		);
	return `${lines.join("\n")}\n`;
}
