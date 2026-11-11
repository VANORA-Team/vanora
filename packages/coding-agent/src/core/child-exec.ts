/** Commands a read-only subtask may run: no shell, irreversible git refused, and a worktree guard. */
import { spawn } from "node:child_process";
import { createHash } from "node:crypto";
import { readFile, rm, rmdir, writeFile } from "node:fs/promises";
import { dirname, join, resolve, sep } from "node:path";
import { deniedGitReason } from "./git-guard.ts";
import { FOREGROUND_LIMIT_MS, markJobDelivered, startJob } from "./jobs.ts";
import { parseStatusEntries, type StatusEntry, statusPaths } from "./worktree-manager.ts";

const MAX_OUTPUT_CHARS = 1024 * 1024;
/** Dirty-file contents kept before a command so a re-modified file can be put back; beyond this only hashes. */
const MAX_SNAPSHOT_BYTES = 32 * 1024 * 1024;

/** Why this argv is refused, or undefined when it may run. */
export function deniedReason(argv: readonly string[]): string | undefined {
	if (!argv[0]) return "An empty command cannot run";
	return deniedGitReason(argv);
}

/** Paths reported by `git status --porcelain=v1 -z`, both sides of a rename. */
export function parseStatusFiles(output: string): string[] {
	return statusPaths(parseStatusEntries(output));
}

export interface ChildExecResult {
	refused?: string;
	exitCode: number | null;
	output: string;
	/** Files the command changed; they are reverted before the result is returned unless `reverted` is false. */
	changed: string[];
	/** False when a writer was live in the worktree and the changes were left in place. */
	reverted?: boolean;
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

/** One dirty path before a command: its content hash, and its content while the snapshot budget lasts. */
interface DirtyFile {
	/** `null` when the path did not exist. */
	hash: string | null;
	content?: Buffer | null;
}

interface WorktreeState {
	entries: StatusEntry[];
	files: Map<string, DirtyFile>;
	/** The worktree's HEAD commit; undefined before the first commit. */
	head?: string;
}

async function readDirty(cwd: string, path: string): Promise<Buffer | null> {
	try {
		return await readFile(join(cwd, path));
	} catch {
		return null;
	}
}

const hashOf = (content: Buffer | null): string | null =>
	content === null ? null : createHash("sha256").update(content).digest("hex");

/** The worktree's dirty paths with their content, so a later write to an already-dirty file shows. */
async function worktreeState(cwd: string): Promise<WorktreeState | undefined> {
	const status = await spawnCollect(
		["git", "status", "--porcelain=v1", "-z", "--untracked-files=all"],
		cwd,
		new AbortController(),
		30_000,
	);
	if (status.exitCode !== 0) return undefined;
	const head = await spawnCollect(["git", "rev-parse", "-q", "--verify", "HEAD"], cwd, new AbortController(), 30_000);
	const entries = parseStatusEntries(status.output);
	const files = new Map<string, DirtyFile>();
	let budget = MAX_SNAPSHOT_BYTES;
	for (const path of statusPaths(entries)) {
		const content = await readDirty(cwd, path);
		const keep = content === null || content.length <= budget;
		if (content && keep) budget -= content.length;
		files.set(path, keep ? { hash: hashOf(content), content } : { hash: hashOf(content) });
	}
	return { entries, files, ...(head.exitCode === 0 ? { head: head.output.trim() } : {}) };
}

/** Remove a file the command created, and the directories it leaves empty, up to the worktree. */
async function removeCreated(cwd: string, path: string): Promise<void> {
	const root = resolve(cwd);
	const target = resolve(root, path);
	if (!target.startsWith(`${root}${sep}`)) return;
	await rm(target, { force: true });
	for (let dir = dirname(target); dir !== root && dir.startsWith(`${root}${sep}`); dir = dirname(dir)) {
		try {
			await rmdir(dir);
		} catch {
			break;
		}
	}
}

/**
 * Undo what a command changed since `before`: a newly modified tracked file is restored from HEAD,
 * a newly created file (untracked, added, or a rename's new side) is deleted, and an already-dirty
 * file whose content hash changed, or that the command cleaned, gets its earlier content back.
 * Returns every path that was touched.
 */
async function auditAndRevert(cwd: string, before: WorktreeState | undefined, revert: boolean): Promise<string[]> {
	if (!before) return [];
	const after = await worktreeState(cwd);
	if (!after) return [];
	const changed = new Set<string>();
	const restoreFromHead: string[] = [];
	const created: string[] = [];
	const unstage: string[] = [];
	const putBack: string[] = [];
	for (const entry of after.entries) {
		for (const path of entry.origPath ? [entry.path, entry.origPath] : [entry.path]) {
			const earlier = before.files.get(path);
			if (earlier) {
				if (earlier.hash !== after.files.get(path)?.hash) {
					changed.add(path);
					putBack.push(path);
				}
				continue;
			}
			changed.add(path);
			if (path === entry.origPath) restoreFromHead.push(path);
			else if (entry.code === "??") created.push(path);
			else if ("ARC".includes(entry.code[0]!)) {
				unstage.push(path);
				created.push(path);
			} else restoreFromHead.push(path);
		}
	}
	// A dirty file the command cleaned (for example with `git checkout`) is lost work too. A file that
	// went clean with its content intact, or while HEAD moved, was committed — by the harness settling
	// a worker in the same worktree — and the command neither changed nor may restore it.
	const committed = after.head !== before.head;
	for (const [path, earlier] of before.files) {
		if (after.files.has(path)) continue;
		if (committed || earlier.hash === hashOf(await readDirty(cwd, path))) continue;
		changed.add(path);
		putBack.push(path);
	}
	// A writer live in the same worktree may own any of these changes: they are recorded, never undone.
	if (!revert) return [...changed].sort();
	if (unstage.length)
		await spawnCollect(["git", "rm", "-q", "-f", "--cached", "--", ...unstage], cwd, new AbortController(), 30_000);
	if (restoreFromHead.length)
		await spawnCollect(["git", "checkout", "HEAD", "--", ...restoreFromHead], cwd, new AbortController(), 30_000);
	for (const path of created) await removeCreated(cwd, path);
	for (const path of putBack) {
		const earlier = before.files.get(path)!;
		if (earlier.content === undefined) continue;
		if (earlier.content === null) await removeCreated(cwd, path);
		else {
			const target = resolve(cwd, path);
			if (target.startsWith(`${resolve(cwd)}${sep}`)) await writeFile(target, earlier.content);
		}
	}
	return [...changed].sort();
}

/** A command of a read-only role that changed the worktree, recorded once its changes were reverted (or kept for a live writer). */
export interface ChildExecViolation {
	at: number;
	command: string;
	files: string[];
	/** False when a writer was live in the worktree, so the changes were left in place. */
	reverted: boolean;
}

const revertNote = (changed: readonly string[], reverted: boolean): string =>
	changed.length === 0
		? ""
		: reverted
			? `\n\n[reverted: ${changed.join(", ")}]`
			: `\n\n[changed while a writer works in this worktree, not reverted: ${changed.join(", ")}]`;

/** Run one command for a read-only subtask to completion, then undo anything it wrote. */
export async function runChildExec(input: {
	argv: readonly string[];
	cwd: string;
	timeoutMs?: number;
	/** Called when the command changed the worktree, after the changes were reverted. */
	onViolation?: (violation: ChildExecViolation) => void;
	/** A writer subtask is live in this worktree: changes are recorded but not reverted. */
	writerLive?: () => boolean;
}): Promise<ChildExecResult> {
	const reason = deniedReason(input.argv);
	if (reason) return { refused: reason, exitCode: null, output: "", changed: [] };
	const before = await worktreeState(input.cwd);
	const ran = await spawnCollect(input.argv, input.cwd, new AbortController(), input.timeoutMs ?? 5 * 60_000);
	const reverted = !input.writerLive?.();
	const changed = await auditAndRevert(input.cwd, before, reverted);
	if (changed.length) input.onViolation?.({ at: Date.now(), command: input.argv.join(" "), files: changed, reverted });
	return { exitCode: ran.exitCode, output: ran.output, changed, reverted };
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
	/** Called when the command changed the worktree, after the changes were reverted. */
	onViolation?: (violation: ChildExecViolation) => void;
	/** A writer subtask is live in this worktree: changes are recorded but not reverted. */
	writerLive?: () => boolean;
}): Promise<ChildExecOutcome> {
	const reason = deniedReason(input.argv);
	if (reason) return { refused: reason, exitCode: null, output: "", changed: [] };
	const before = await worktreeState(input.cwd);
	const command = input.argv.join(" ");
	const audit = async (): Promise<{ changed: string[]; reverted: boolean }> => {
		const reverted = !input.writerLive?.();
		const changed = await auditAndRevert(input.cwd, before, reverted);
		if (changed.length) input.onViolation?.({ at: Date.now(), command, files: changed, reverted });
		return { changed, reverted };
	};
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
		const { changed, reverted } = await audit();
		job.update(revertNote(changed, reverted));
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
	const { changed, reverted } = await audit();
	// The inline result carries `changed` itself, but `job_output` readers only see the snapshot.
	job.update(revertNote(changed, reverted));
	job.finish(raced.ran.exitCode === null ? "killed" : "exited", raced.ran.exitCode);
	return { exitCode: raced.ran.exitCode, output: raced.ran.output, changed, reverted };
}
