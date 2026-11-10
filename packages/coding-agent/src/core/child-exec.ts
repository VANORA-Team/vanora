/** Commands a read-only subtask may run: no shell, an allowlist of irreversible refusals, and a worktree guard. */
import { spawn } from "node:child_process";
import { FOREGROUND_LIMIT_MS, markJobDelivered, startJob } from "./jobs.ts";

const MAX_OUTPUT_CHARS = 1024 * 1024;

/** Subcommands refused even for a read-only role; `fetch` stays allowed because the worktree cannot change. */
const DENIED: readonly (readonly string[])[] = [
	["git", "push"],
	["git", "reset"],
	["git", "clean"],
	["git", "apply"],
	["git", "commit"],
	["git", "checkout"],
	["git", "switch"],
	["git", "merge"],
	["git", "rebase"],
	["git", "stash"],
];

/** Why this argv is refused, or undefined when it may run. */
export function deniedReason(argv: readonly string[]): string | undefined {
	const [executable, subcommand] = argv;
	if (!executable) return "An empty command cannot run";
	if (executable !== "git") return undefined;
	const denied = DENIED.find(([tool, verb]) => tool === executable && verb === subcommand);
	return denied ? `git ${subcommand} changes the repository and is refused for a read-only subtask` : undefined;
}

/** Files reported by `git status --porcelain -z`. */
export function parseStatusFiles(output: string): string[] {
	return output
		.split("\0")
		.map((entry) => entry.slice(3).trim())
		.filter(Boolean);
}

export interface ChildExecResult {
	refused?: string;
	exitCode: number | null;
	output: string;
	/** Files the command changed; they are reverted before the result is returned. */
	changed: string[];
}

interface SpawnOutcome {
	exitCode: number | null;
	output: string;
}

function spawnCollect(
	argv: readonly string[],
	cwd: string,
	abort: AbortController,
	timeoutMs: number,
): Promise<SpawnOutcome> {
	return new Promise((resolve) => {
		const [executable, ...args] = argv;
		const child = spawn(executable!, args, {
			cwd,
			shell: false,
			windowsHide: true,
			stdio: ["ignore", "pipe", "pipe"],
			signal: abort.signal,
		});
		const outcome: { exitCode: number | null; output: string } = { exitCode: null, output: "" };
		let truncated = false;
		const collect = (chunk: Buffer | string): void => {
			if (truncated) return;
			const text = typeof chunk === "string" ? chunk : chunk.toString("utf8");
			const room = MAX_OUTPUT_CHARS - outcome.output.length;
			truncated = text.length > room;
			outcome.output += text.slice(0, Math.max(0, room));
		};
		let timer: NodeJS.Timeout | undefined;
		// Either `close` or a failed spawn settles the combined output; the guard makes both safe.
		const settle = (exitCode: number | null): void => {
			clearTimeout(timer);
			resolve({ exitCode, output: outcome.output });
		};
		timer = setTimeout(() => {
			try {
				child.kill();
			} catch {
				// A child that never started has nothing to kill.
			}
		}, timeoutMs);
		timer.unref?.();
		child.stdout?.on("data", collect);
		child.stderr?.on("data", collect);
		child.once("close", (code) => settle(code ?? null));
		child.once("error", () => settle(null));
	});
}

/** The worktree's dirty files, used to detect a command that wrote outside its lease. */
async function dirtyFiles(cwd: string): Promise<string[]> {
	const status = await spawnCollect(["git", "status", "--porcelain", "-z"], cwd, new AbortController(), 30_000);
	if (status.exitCode !== 0) return [];
	return parseStatusFiles(status.output);
}

/** Restore the given files, leaving everything else in the worktree untouched. */
async function revertFiles(cwd: string, files: readonly string[]): Promise<void> {
	if (files.length === 0) return;
	await spawnCollect(["git", "checkout", "--", ...files], cwd, new AbortController(), 30_000);
}

/** The files a command newly wrote compared with `before`, reverted in place. */
async function auditAndRevert(cwd: string, before: readonly string[]): Promise<string[]> {
	const after = await dirtyFiles(cwd);
	const changed = after.filter((file) => !before.includes(file));
	if (changed.length > 0) await revertFiles(cwd, changed);
	return changed;
}

const revertNote = (changed: readonly string[]): string =>
	changed.length === 0 ? "" : `\n\n[reverted: ${changed.join(", ")}]`;

/** Run one command for a read-only subtask to completion, then undo anything it wrote. */
export async function runChildExec(input: {
	argv: readonly string[];
	cwd: string;
	timeoutMs?: number;
}): Promise<ChildExecResult> {
	const reason = deniedReason(input.argv);
	if (reason) return { refused: reason, exitCode: null, output: "", changed: [] };
	const before = await dirtyFiles(input.cwd);
	const ran = await spawnCollect(input.argv, input.cwd, new AbortController(), input.timeoutMs ?? 5 * 60_000);
	const changed = await auditAndRevert(input.cwd, before);
	return { exitCode: ran.exitCode, output: ran.output, changed };
}

export interface ChildExecJob {
	jobId: string;
	command: string;
}

export type ChildExecOutcome = ChildExecResult | ChildExecJob;

/** Whether the outcome handed the model a running job instead of a finished result. */
export function isChildExecJob(outcome: ChildExecOutcome): outcome is ChildExecJob {
	return "jobId" in outcome;
}

/**
 * Run one command for a read-only subtask as a registered job: a command that outlives the
 * foreground limit keeps running and its settled result is steered into `sessionId`.
 */
export async function runChildExecJobbed(input: {
	argv: readonly string[];
	cwd: string;
	sessionId?: string;
	timeoutMs?: number;
}): Promise<ChildExecOutcome> {
	const reason = deniedReason(input.argv);
	if (reason) return { refused: reason, exitCode: null, output: "", changed: [] };
	const before = await dirtyFiles(input.cwd);
	const abort = new AbortController();
	const job = startJob({
		command: input.argv.join(" "),
		cwd: input.cwd,
		...(input.sessionId ? { sessionId: input.sessionId } : {}),
		kill: () => abort.abort(),
		background: true,
	});
	const settle = async (ran: SpawnOutcome): Promise<void> => {
		// What the revert did matters to a call that returned long ago, so the delivery note
		// joins the job's output before the finish steers the snapshot into the session.
		const changed = await auditAndRevert(input.cwd, before);
		job.update(revertNote(changed));
		job.finish(ran.exitCode === null ? "killed" : "exited", ran.exitCode);
	};
	const running = spawnCollect(input.argv, input.cwd, abort, input.timeoutMs ?? 5 * 60_000);
	let foregroundTimer: NodeJS.Timeout | undefined;
	const raced = await Promise.race([
		running.then((ran) => ({ kind: "done" as const, ran })),
		new Promise<{ kind: "limit" }>((resolve) => {
			foregroundTimer = setTimeout(() => resolve({ kind: "limit" }), FOREGROUND_LIMIT_MS);
		}),
	]);
	if (foregroundTimer) clearTimeout(foregroundTimer);
	// The 30-minute job cap is the timer `startJob` already owns.
	if (raced.kind === "limit") {
		void running.then(settle);
		return { jobId: job.id, command: input.argv.join(" ") };
	}
	// Delivered inline in this tool call's result, so the finish must not steer the session again.
	markJobDelivered(job.id);
	const changed = await auditAndRevert(input.cwd, before);
	// The inline result carries `changed` itself, but `job_output` readers only see the snapshot.
	job.update(revertNote(changed));
	job.finish(raced.ran.exitCode === null ? "killed" : "exited", raced.ran.exitCode);
	return { exitCode: raced.ran.exitCode, output: raced.ran.output, changed };
}
