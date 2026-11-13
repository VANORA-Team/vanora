import { spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { lstat, mkdir, readFile, realpath, rename, rm, writeFile } from "node:fs/promises";
import { basename, dirname, isAbsolute, relative, resolve, sep } from "node:path";

import { reapplyConflictedBranch } from "./merge-queue.ts";

export interface WorktreeManagerOptions {
	repoPath: string;
	worktreeRoot?: string;
	sessionId: string;
}

export interface WorktreeSnapshot {
	id: string;
	name: string;
	path: string;
	branch?: string;
	head: string;
	primary: boolean;
	dirty: boolean;
	changedFiles: number;
}

export interface ResolvedWorktree {
	id: string;
	cwd: string;
	/** The branch the worktree checks out, when it has one. */
	branch?: string;
}

interface GitWorktree {
	path: string;
	head: string;
	branch?: string;
	prunable: boolean;
}

interface StoredWorktree {
	id: string;
	name: string;
	path: string;
	createdAt: string;
	/** Owning session id. Legacy records written before session scoping have no owner until claimed. */
	sessionId?: string;
	baseRef?: string;
	/** The commit `baseRef` resolved to when the worktree was created. */
	baseSha?: string;
	/**
	 * The branch the manager created with `git worktree add -b`, remembered so removal deletes
	 * that branch even after the worktree's checked-out branch was switched by hand.
	 */
	branch?: string;
}

interface WorktreeRegistry {
	version: 1;
	worktrees: StoredWorktree[];
}

interface GitResult {
	stdout: string;
	stderr: string;
	code: number;
}

const MAX_GIT_OUTPUT_BYTES = 1024 * 1024;

function runGit(cwd: string, args: string[]): Promise<GitResult> {
	return new Promise((resolveResult, reject) => {
		let child: ReturnType<typeof spawn>;
		try {
			child = spawn("git", args, {
				cwd,
				shell: false,
				windowsHide: true,
				stdio: ["ignore", "pipe", "pipe"],
			});
		} catch (error) {
			reject(error);
			return;
		}
		const stdout: Buffer[] = [];
		const stderr: Buffer[] = [];
		let outputBytes = 0;
		let outputLimitExceeded = false;
		const collect = (chunks: Buffer[], chunk: Buffer | string) => {
			const data = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
			const available = MAX_GIT_OUTPUT_BYTES - outputBytes;
			if (available > 0) {
				const kept = data.subarray(0, available);
				chunks.push(kept);
				outputBytes += kept.length;
			}
			if (data.length > available) outputLimitExceeded = true;
		};
		child.stdout?.on("data", (chunk: Buffer | string) => collect(stdout, chunk));
		child.stderr?.on("data", (chunk: Buffer | string) => collect(stderr, chunk));
		child.once("error", reject);
		child.once("close", (code) => {
			if (outputLimitExceeded) {
				reject(new Error(`git ${args[0]} exceeded the ${MAX_GIT_OUTPUT_BYTES}-byte output limit`));
				return;
			}
			resolveResult({
				stdout: Buffer.concat(stdout).toString("utf8"),
				stderr: Buffer.concat(stderr).toString("utf8"),
				code: code ?? 1,
			});
		});
	});
}

/**
 * Streams a command's stdout and reports the first slice that holds anything but separators:
 * the child is killed as soon as content appears, so huge listings (every ignored file in a
 * big repository) never get buffered. Undefined means the listing is empty.
 */
function firstOutputContent(cwd: string, args: string[]): Promise<string | undefined> {
	return new Promise((resolveProbe, reject) => {
		let child: ReturnType<typeof spawn>;
		try {
			child = spawn("git", args, {
				cwd,
				shell: false,
				windowsHide: true,
				stdio: ["ignore", "pipe", "pipe"],
			});
		} catch (error) {
			reject(error);
			return;
		}
		let buffered = "";
		let settled = false;
		let stderrTail = "";
		child.stdout?.on("data", (chunk: Buffer | string) => {
			if (settled) return;
			buffered += Buffer.isBuffer(chunk) ? chunk.toString("utf8") : chunk;
			if (buffered.split("").some((character) => character !== "\0" && character.trim().length > 0)) {
				settled = true;
				child.kill();
				resolveProbe(buffered.slice(0, 200));
			}
		});
		child.stderr?.on("data", (chunk: Buffer | string) => {
			if (stderrTail.length < 4096) stderrTail += Buffer.isBuffer(chunk) ? chunk.toString("utf8") : chunk;
		});
		child.once("error", reject);
		child.once("close", (code) => {
			if (settled) return;
			if ((code ?? 1) !== 0) reject(new Error(stderrTail.trim() || `git ${args[0]} failed with code ${code}`));
			else resolveProbe(undefined);
		});
	});
}

function parseWorktreeList(output: string): GitWorktree[] {
	const worktrees: GitWorktree[] = [];
	let current: Partial<GitWorktree> = {};
	const finish = () => {
		if (current.path && current.head) {
			worktrees.push({
				path: current.path,
				head: current.head,
				...(current.branch ? { branch: current.branch } : {}),
				prunable: current.prunable ?? false,
			});
		}
		current = {};
	};
	for (const field of output.split("\0")) {
		if (!field) {
			finish();
			continue;
		}
		if (field.startsWith("worktree ")) current.path = field.slice("worktree ".length);
		else if (field.startsWith("HEAD ")) current.head = field.slice("HEAD ".length);
		else if (field.startsWith("branch refs/heads/")) current.branch = field.slice("branch refs/heads/".length);
		else if (field === "detached") current.branch = undefined;
		else if (field.startsWith("prunable ")) current.prunable = true;
	}
	finish();
	return worktrees;
}

function pathKey(path: string): string {
	return process.platform === "win32" ? path.toLowerCase() : path;
}

function slug(value: string): string {
	const normalized = value
		.normalize("NFKD")
		.replace(/[\u0300-\u036f]/g, "")
		.toLowerCase()
		.replace(/[^a-z0-9]+/g, "-")
		.replace(/^-+|-+$/g, "")
		.slice(0, 48)
		.replace(/-+$/g, "");
	return normalized || "worktree";
}

function isWithin(parent: string, child: string): boolean {
	const rel = relative(parent, child);
	return rel === "" || (rel !== ".." && !rel.startsWith(`..${sep}`) && !isAbsolute(rel));
}

/** One entry of `git status --porcelain=v1 -z`: its two-letter code, path and, for a rename or copy, the source path. */
export interface StatusEntry {
	code: string;
	path: string;
	origPath?: string;
}

/** Parse `git status --porcelain=v1 -z`; a rename or copy entry is followed by its source path. */
export function parseStatusEntries(status: string): StatusEntry[] {
	const fields = status.split("\0");
	const entries: StatusEntry[] = [];
	for (let index = 0; index < fields.length; index++) {
		const field = fields[index]!;
		if (field.length < 4) continue;
		const code = field.slice(0, 2);
		const entry: StatusEntry = { code, path: field.slice(3) };
		if (code.includes("R") || code.includes("C")) {
			index += 1;
			const origPath = fields[index];
			if (origPath) entry.origPath = origPath;
		}
		entries.push(entry);
	}
	return entries;
}

/** Every path a status names: changed files plus the source side of renames. */
export function statusPaths(entries: readonly StatusEntry[]): string[] {
	return [...new Set(entries.flatMap((entry) => (entry.origPath ? [entry.path, entry.origPath] : [entry.path])))];
}

async function canonicalPath(path: string): Promise<string> {
	try {
		return await realpath(path);
	} catch {
		return resolve(path);
	}
}

export class WorktreeManager {
	private readonly requestedRepoPath: string;
	private readonly requestedWorktreeRoot?: string;
	private readonly sessionId: string;
	private repoRoot = "";
	private gitCommonDir = "";
	private registryPath = "";
	private worktreeRoot = "";
	private readyPromise?: Promise<void>;
	private operationTail: Promise<void> = Promise.resolve();
	private readonly statusCache = new Map<string, boolean>();
	/** Names from the last registry read, so display never waits on git. */
	private readonly nameCache = new Map<string, string>();
	/** Names ever seen: a removed worktree keeps its name for labels and activity lines instead of reading unnamed. */
	private readonly lastKnownNames = new Map<string, string>();
	/** Branches from the last registry read, so the git guard scopes ref changes without waiting on git. */
	private readonly branchCache = new Map<string, string>();
	private readonly lastKnownBranches = new Map<string, string>();
	private statusRefresh?: Promise<void>;

	private constructor(options: WorktreeManagerOptions) {
		this.requestedRepoPath = options.repoPath;
		this.requestedWorktreeRoot = options.worktreeRoot;
		this.sessionId = options.sessionId;
	}

	static async open(options: WorktreeManagerOptions): Promise<WorktreeManager> {
		const manager = new WorktreeManager(options);
		await manager.ensureReady();
		return manager;
	}

	async list(): Promise<WorktreeSnapshot[]> {
		const { records, worktreesByPath } = await this.registrySnapshot();
		const candidates: Array<{ record: StoredWorktree; worktree: GitWorktree }> = [];
		for (const record of records) {
			if (!this.ownsRecord(record)) continue;
			const worktree = worktreesByPath.get(pathKey(record.path));
			if (!worktree || worktree.prunable) continue;
			candidates.push({ record, worktree });
		}
		return Promise.all(
			candidates.map(async ({ record, worktree }) => {
				const status = await this.readWorktreeStatus(worktree.path, record.id);
				this.statusCache.set(pathKey(record.path), status.dirty);
				return {
					id: record.id,
					name: record.name,
					path: record.path,
					...(worktree.branch ? { branch: worktree.branch } : {}),
					head: worktree.head,
					primary: record.id === "root",
					dirty: status.dirty,
					changedFiles: status.changedFiles,
				};
			}),
		);
	}

	async listCached(): Promise<WorktreeSnapshot[]> {
		const { records, worktreesByPath } = await this.registrySnapshot();
		const snapshots: WorktreeSnapshot[] = [];
		for (const record of records) {
			if (!this.ownsRecord(record)) continue;
			const worktree = worktreesByPath.get(pathKey(record.path));
			if (!worktree || worktree.prunable) continue;
			snapshots.push({
				id: record.id,
				name: record.name,
				path: record.path,
				...(worktree.branch ? { branch: worktree.branch } : {}),
				head: worktree.head,
				primary: record.id === "root",
				dirty: this.statusCache.get(pathKey(record.path)) ?? false,
				changedFiles: 0,
			});
		}
		void this.refreshStatuses().catch(() => {
			// Background cache warming is best-effort; list() surfaces status errors.
		});
		return snapshots;
	}

	async refreshStatuses(): Promise<void> {
		if (this.statusRefresh) return this.statusRefresh;
		const run = (async () => {
			const { records, worktreesByPath } = await this.registrySnapshot();
			await Promise.all(
				records.map(async (record) => {
					if (!this.ownsRecord(record)) return;
					const worktree = worktreesByPath.get(pathKey(record.path));
					if (!worktree || worktree.prunable) return;
					try {
						const status = await this.readWorktreeStatus(worktree.path, record.id);
						this.statusCache.set(pathKey(record.path), status.dirty);
					} catch {
						// Cache warming is best-effort; list() reports status errors.
					}
				}),
			);
		})();
		this.statusRefresh = run.finally(() => {
			this.statusRefresh = undefined;
		});
		return this.statusRefresh;
	}

	/** Name of a worktree from the last registry read; a removed one keeps its last-known name. Read-only, for display. */
	cachedName(id: string): string | undefined {
		return this.nameCache.get(id) ?? this.lastKnownNames.get(id);
	}

	/** Branch a worktree checks out, from the last registry read. Read-only, for the git guard's scope. */
	cachedBranch(id: string): string | undefined {
		return this.branchCache.get(id) ?? this.lastKnownBranches.get(id);
	}

	async inspect(id: string): Promise<WorktreeSnapshot> {
		const snapshot = (await this.list()).find((worktree) => worktree.id === id);
		if (!snapshot) throw new Error(`Unknown or missing worktree: ${id}`);
		return snapshot;
	}

	async resolveWorktree(id: string): Promise<ResolvedWorktree | undefined> {
		const record = await this.resolveRecord(id);
		if (!record) return undefined;
		const common = await this.git(record.path, ["rev-parse", "--git-common-dir"]);
		if (common.code !== 0 || !common.stdout.trim()) {
			throw new Error(`Could not resolve the shared Git directory for worktree ${id}`);
		}
		const commonDir = await canonicalPath(resolve(record.path, common.stdout.trim()));
		if (pathKey(commonDir) !== pathKey(this.gitCommonDir)) {
			throw new Error(`Worktree ${id} belongs to a different Git repository`);
		}
		return { id: record.id, cwd: record.path, ...(record.branch ? { branch: record.branch } : {}) };
	}

	async create(input: { name: string; branch?: string; baseRef?: string; path?: string }): Promise<WorktreeSnapshot> {
		return this.withLock(async () => {
			await this.ensureReady();
			const name = input.name.trim();
			if (!name) throw new Error("Worktree name is required");
			const id = `wt-${randomUUID().slice(0, 8)}`;
			let path = this.resolveCreatePath(input.path, `${slug(name)}-${id.slice(3)}`);
			const baseRef = input.baseRef?.trim() || "HEAD";
			const base = await this.git(this.repoRoot, [
				"rev-parse",
				"--verify",
				"--end-of-options",
				`${baseRef}^{commit}`,
			]);
			if (base.code !== 0 || !base.stdout.trim()) throw new Error(`Unknown worktree base revision: ${baseRef}`);
			const requestedBranch = input.branch?.trim();
			const branch = requestedBranch || (await this.nextAvailableBranch(`vanora/${slug(name)}`));
			if (!branch || branch.startsWith("-")) throw new Error("Invalid branch name");
			const branchCheck = await this.git(this.repoRoot, ["check-ref-format", "--branch", branch]);
			if (branchCheck.code !== 0) throw new Error(`Invalid branch name: ${branch}`);
			try {
				await lstat(path);
				throw new Error(`Worktree path already exists: ${path}`);
			} catch (error) {
				if (error instanceof Error && error.message.startsWith("Worktree path already exists:")) throw error;
				if ((error as NodeJS.ErrnoException).code !== "ENOENT") throw error;
			}
			await mkdir(dirname(path), { recursive: true });
			const canonicalParent = await realpath(dirname(path));
			if (!isWithin(this.worktreeRoot, canonicalParent)) {
				throw new Error("Worktree path resolves outside the configured worktree root");
			}
			path = resolve(canonicalParent, basename(path));
			const added = await this.git(this.repoRoot, ["worktree", "add", "-b", branch, "--", path, base.stdout.trim()]);
			if (added.code !== 0)
				throw new Error(`Could not create worktree: ${added.stderr.trim() || added.stdout.trim()}`);
			const canonical = await canonicalPath(path);
			const records = await this.readRegistry();
			records.push({
				id,
				name,
				path: canonical,
				createdAt: new Date().toISOString(),
				sessionId: this.sessionId,
				baseRef,
				baseSha: base.stdout.trim(),
				branch,
			});
			await this.writeRegistry(records);
			const snapshot = await this.gitWorktreeForPath(canonical);
			if (!snapshot) throw new Error(`Git created worktree but it could not be listed: ${canonical}`);
			return {
				id,
				name,
				path: canonical,
				branch: snapshot.branch,
				head: snapshot.head,
				primary: false,
				dirty: false,
				changedFiles: 0,
			};
		});
	}

	/** Drops a half-done rebase in a worktree; a no-op when no rebase is in progress. */
	async abortRebase(id: string): Promise<void> {
		return this.withLock(() => this.doAbortRebase(id));
	}

	private async doAbortRebase(id: string): Promise<void> {
		await this.ensureReady();
		const records = await this.refreshRegistry();
		const record = records.find((candidate) => candidate.id === id && this.ownsRecord(candidate));
		if (!record) throw new Error(`Worktree ${id} is unknown or missing`);
		await this.git(record.path, ["rebase", "--abort"]);
	}

	/**
	 * Replay a worktree branch's own changes on top of `ontoSha` as uncommitted work, for a branch
	 * whose rebase onto that commit conflicts. The branch moves to `ontoSha` (its previous head stays
	 * reachable under `refs/vanora/reapplied/<id>`); its combined diff since the merge base is applied
	 * with a three-way merge, so hunks that do not apply are left as conflict markers in the working
	 * tree. No rebase, merge or cherry-pick is left in progress: the files can be fixed by any editor
	 * and committed by `commitAll`. Returns the conflicted paths.
	 */
	async reapplyOnto(id: string, ontoSha: string): Promise<{ conflicts: string[]; previousHead: string }> {
		return this.withLock(() => this.doReapplyOnto(id, ontoSha));
	}

	private async doReapplyOnto(id: string, ontoSha: string): Promise<{ conflicts: string[]; previousHead: string }> {
		await this.ensureReady();
		if (id === "root") throw new Error("The harness never rewrites the primary worktree");
		const records = await this.refreshRegistry();
		const record = records.find((candidate) => candidate.id === id && this.ownsRecord(candidate));
		if (!record) throw new Error(`Worktree ${id} is unknown or missing`);
		const cwd = record.path;
		await this.requireCommittable(cwd);
		// Untracked files do not block a three-way apply: only the tracked tree must be clean.
		const status = await this.git(cwd, ["status", "--porcelain=v1", "-z", "--untracked-files=no"]);
		if (status.code !== 0 || status.stdout)
			throw new Error(`Reapplying requires a clean worktree; ${cwd} has uncommitted changes`);
		const head = await this.git(cwd, ["rev-parse", "HEAD"]);
		if (head.code !== 0) throw new Error(`Could not read HEAD of ${cwd}: ${head.stderr.trim()}`);
		const previousHead = head.stdout.trim();
		const base = await this.git(cwd, ["merge-base", previousHead, ontoSha]);
		if (base.code !== 0 || !base.stdout.trim())
			throw new Error(`The branch in ${cwd} shares no history with ${ontoSha}: ${base.stderr.trim()}`);
		// The patch goes straight to a file: decoding it would corrupt non-UTF-8 content.
		const patch = resolve(this.gitCommonDir, `vanora-reapply-${randomUUID()}.patch`);
		try {
			const diff = await this.git(cwd, [
				"diff",
				"--binary",
				"--full-index",
				`--output=${patch}`,
				base.stdout.trim(),
				previousHead,
			]);
			if (diff.code !== 0) throw new Error(`Could not diff the branch in ${cwd}: ${diff.stderr.trim()}`);
			const kept = await this.git(cwd, ["update-ref", `refs/vanora/reapplied/${id}`, previousHead]);
			if (kept.code !== 0) throw new Error(`Could not keep the previous head of ${cwd}: ${kept.stderr.trim()}`);
			const moved = await this.git(cwd, ["reset", "-q", "--hard", ontoSha]);
			if (moved.code !== 0) throw new Error(`Could not move ${cwd} onto ${ontoSha}: ${moved.stderr.trim()}`);
			if ((await lstat(patch)).size === 0) return { conflicts: [], previousHead };
			const applied = await this.git(cwd, ["apply", "--3way", "--whitespace=nowarn", patch]);
			const unmerged = await this.git(cwd, ["diff", "--name-only", "--diff-filter=U", "-z"]);
			const conflicts = unmerged.stdout.split("\0").filter(Boolean);
			if (applied.code !== 0 && conflicts.length === 0) {
				// Nothing was left to resolve, so the patch failed outright: put the branch back.
				await this.git(cwd, ["reset", "-q", "--hard", previousHead]);
				throw new Error(`Could not reapply the branch in ${cwd}: ${applied.stderr.trim()}`);
			}
			return { conflicts, previousHead };
		} finally {
			await rm(patch, { force: true });
		}
	}

	/** Refuses a worktree whose HEAD is detached or that is in the middle of a rebase, merge, cherry-pick or revert. */
	private async requireCommittable(cwd: string): Promise<void> {
		const branch = await this.git(cwd, ["symbolic-ref", "-q", "HEAD"]);
		if (branch.code !== 0) throw new Error(`HEAD of ${cwd} is detached; the harness commits only on a branch`);
		for (const marker of ["rebase-merge", "rebase-apply", "MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD"]) {
			const path = await this.git(cwd, ["rev-parse", "--git-path", marker]);
			if (path.code !== 0) throw new Error(`Could not inspect ${cwd}: ${path.stderr.trim()}`);
			const exists = await lstat(resolve(cwd, path.stdout.trim())).then(
				() => true,
				() => false,
			);
			if (exists)
				throw new Error(
					`${cwd} is in the middle of a ${marker.startsWith("rebase") ? "rebase" : marker === "MERGE_HEAD" ? "merge" : marker === "REVERT_HEAD" ? "revert" : "cherry-pick"}; the harness does not commit into it`,
				);
		}
	}

	async integrate(
		sourceId: string,
		targetId: string,
		/**
		 * Given, a conflicted rebase is recovered in place instead of being left half-done: the
		 * rebase is aborted, the branch's changes are reapplied onto the source, and a clean
		 * reapply is committed under `commitTitle`.
		 */
		options?: { commitTitle?: string },
	): Promise<{
		state: "rebased" | "already_integrated" | "conflict";
		sourceId: string;
		targetId: string;
		/** The source commit the target now contains; integration works on this SHA, not the branch name. */
		sourceSha: string;
		message: string;
	}> {
		return this.withLock(async () => {
			await this.ensureReady();
			if (sourceId === targetId) throw new Error("Source and target worktrees must differ");
			const records = await this.refreshRegistry();
			const sourceRecord = records.find((record) => record.id === sourceId && this.ownsRecord(record));
			const targetRecord = records.find((record) => record.id === targetId && this.ownsRecord(record));
			if (!sourceRecord || !targetRecord) throw new Error("Source or target worktree is unknown or missing");
			const source = await this.gitWorktreeForPath(sourceRecord.path);
			const target = await this.gitWorktreeForPath(targetRecord.path);
			if (!source || !target) throw new Error("Source or target worktree is missing");
			if (!source.branch || !target.branch)
				throw new Error("Integration requires source and target worktrees on named branches");
			for (const worktree of [source, target]) {
				// Untracked files do not block a rebase: only the tracked tree must be clean, so
				// scratch notes and reports that were never committed stay where they are.
				const status = await this.git(worktree.path, ["status", "--porcelain=v1", "-z", "--untracked-files=no"]);
				if (status.code !== 0) throw new Error(`Could not inspect worktree ${worktree.path}`);
				if (status.stdout)
					throw new Error(`Integration requires clean worktrees; ${worktree.path} has uncommitted changes`);
			}
			// Resolve the source once: a branch that moves while this runs does not change what lands.
			const sourceSha = source.head;
			const alreadyIntegrated = await this.git(target.path, ["merge-base", "--is-ancestor", sourceSha, "HEAD"]);
			if (alreadyIntegrated.code === 0) {
				return {
					state: "already_integrated",
					sourceId,
					targetId,
					sourceSha,
					message: "Source branch is already in the target history",
				};
			}
			if (alreadyIntegrated.code !== 1)
				throw new Error(`Could not compare branches: ${alreadyIntegrated.stderr.trim()}`);
			const advanceTarget = await this.git(target.path, ["rebase", sourceSha]);
			if (advanceTarget.code !== 0) {
				const conflictPaths = await this.git(target.path, ["diff", "--name-only", "--diff-filter=U", "-z"]);
				const conflicts = conflictPaths.stdout.split("\0").filter(Boolean);
				if (conflicts.length) {
					if (options) {
						// No agent may run `git rebase --continue`, so the rebase is recovered here: it is
						// aborted and the branch's changes are reapplied onto the source as plain edits.
						// The unlocked cores are used directly: this runs inside the manager's lock.
						const recovery = await reapplyConflictedBranch(
							{
								abortRebase: (id) => this.doAbortRebase(id),
								reapplyOnto: (id, ontoSha) => this.doReapplyOnto(id, ontoSha),
								commitAll: (id, message) => this.doCommitAll(id, message),
							},
							targetId,
							sourceSha,
							options.commitTitle,
						);
						return {
							state: recovery.state,
							sourceId,
							targetId,
							sourceSha,
							message: recovery.message,
						};
					}
					return {
						state: "conflict",
						sourceId,
						targetId,
						sourceSha,
						message: `Rebase conflict rebasing ${target.branch} onto ${source.branch} in ${target.path}: ${conflicts.join(", ")}`,
					};
				}
				throw new Error(
					`Could not rebase ${target.branch} onto ${source.branch}: ${advanceTarget.stderr.trim() || advanceTarget.stdout.trim()}`,
				);
			}
			return {
				state: "rebased",
				sourceId,
				targetId,
				sourceSha,
				message: `Rebased target branch ${target.branch} onto source ${source.branch} (${sourceSha.slice(0, 12)}) without a merge commit`,
			};
		});
	}

	/** Refresh the display names from the registry; names seen before stay remembered after removal. */
	async refreshNames(): Promise<void> {
		const records = await this.refreshRegistry();
		for (const [id, name] of this.nameCache) this.lastKnownNames.set(id, name);
		this.nameCache.clear();
		for (const record of records) {
			this.nameCache.set(record.id, record.name);
			this.lastKnownNames.set(record.id, record.name);
			if (record.branch) {
				this.branchCache.set(record.id, record.branch);
				this.lastKnownBranches.set(record.id, record.branch);
			}
		}
	}

	/** The commit a worktree's branch currently points at. */
	async headCommit(id: string): Promise<string> {
		await this.ensureReady();
		const records = await this.refreshRegistry();
		const record = records.find((worktree) => worktree.id === id && this.ownsRecord(worktree));
		if (!record) throw new Error(`Unknown or missing worktree: ${id}`);
		const head = await this.git(record.path, ["rev-parse", "HEAD"]);
		if (head.code !== 0) throw new Error(`Could not read HEAD of ${record.path}: ${head.stderr.trim()}`);
		return head.stdout.trim();
	}

	/** The commit where two worktrees' HEAD commits diverged, resolved as SHAs. */
	async mergeBase(firstId: string, secondId: string): Promise<string> {
		const [first, second] = await Promise.all([this.headCommit(firstId), this.headCommit(secondId)]);
		const base = await this.git(this.repoRoot, ["merge-base", first, second]);
		if (base.code !== 0 || !base.stdout.trim())
			throw new Error(`Worktrees ${firstId} and ${secondId} share no history: ${base.stderr.trim()}`);
		return base.stdout.trim();
	}

	/** Every path the worktree's status names, untracked files included, both sides of a rename. */
	async changedFiles(id: string): Promise<string[]> {
		const record = await this.resolveRecord(id);
		if (!record) throw new Error(`Unknown or missing worktree: ${id}`);
		const status = await this.git(record.path, ["status", "--porcelain=v1", "-z", "--untracked-files=all"]);
		if (status.code !== 0) throw new Error(`Could not inspect worktree ${id}: ${status.stderr.trim()}`);
		return statusPaths(parseStatusEntries(status.stdout));
	}

	/** Files that differ between `fromSha` and the worktree's HEAD commit. */
	async diffFiles(id: string, fromSha: string): Promise<string[]> {
		const record = await this.resolveRecord(id);
		if (!record) throw new Error(`Unknown or missing worktree: ${id}`);
		const diff = await this.git(record.path, ["diff", "--name-only", "-z", "--end-of-options", fromSha, "HEAD"]);
		if (diff.code !== 0) throw new Error(`Could not diff worktree ${id} against ${fromSha}: ${diff.stderr.trim()}`);
		return diff.stdout.split("\0").filter(Boolean);
	}

	/**
	 * Commit every change in the worktree (`git add -A`) on its branch. Returns the new commit, or
	 * undefined when nothing changed. A failed commit unstages again and throws with git's reason.
	 */
	async commitAll(id: string, message: string): Promise<string | undefined> {
		return this.withLock(() => this.doCommitAll(id, message));
	}

	private async doCommitAll(id: string, message: string): Promise<string | undefined> {
		await this.ensureReady();
		if (id === "root") throw new Error("The harness never commits in the primary worktree");
		const records = await this.refreshRegistry();
		const record = records.find((worktree) => worktree.id === id && this.ownsRecord(worktree));
		if (!record) throw new Error(`Unknown or missing worktree: ${id}`);
		await this.requireCommittable(record.path);
		const added = await this.git(record.path, ["add", "-A"]);
		if (added.code !== 0) throw new Error(`git add failed: ${added.stderr.trim() || added.stdout.trim()}`);
		const staged = await this.git(record.path, ["diff", "--cached", "--quiet"]);
		if (staged.code === 0) return undefined;
		const committed = await this.git(record.path, ["commit", "-q", "-m", message]);
		if (committed.code !== 0) {
			await this.git(record.path, ["reset", "-q"]);
			throw new Error(`git commit failed: ${committed.stderr.trim() || committed.stdout.trim()}`);
		}
		const head = await this.git(record.path, ["rev-parse", "HEAD"]);
		if (head.code !== 0) throw new Error(`Could not read HEAD of ${record.path}: ${head.stderr.trim()}`);
		return head.stdout.trim();
	}

	/** Throws the reason `remove(id)` would refuse, without removing anything. */
	async assertRemovable(id: string): Promise<void> {
		await this.withLock(async () => {
			await this.removalPlan(id);
		});
	}

	async remove(id: string): Promise<void> {
		await this.withLock(async () => {
			const { path, deletableBranch } = await this.removalPlan(id);
			const removed = await this.git(this.repoRoot, ["worktree", "remove", "--", path]);
			if (removed.code !== 0) throw new Error(`Could not remove worktree: ${removed.stderr.trim()}`);
			if (deletableBranch) {
				// Force: the user ordered the deletion, and an unmerged branch is not a reason to refuse.
				const branch = await this.git(this.repoRoot, ["branch", "-D", "--", deletableBranch]);
				if (branch.code !== 0)
					throw new Error(`Could not delete worktree branch ${deletableBranch}: ${branch.stderr.trim()}`);
			}
			await this.refreshRegistry();
		});
	}

	/** Every check removal makes, under the caller's lock: the checkout to remove and the branch that dies with it. */
	private async removalPlan(id: string): Promise<{ path: string; deletableBranch?: string }> {
		await this.ensureReady();
		if (id === "root") throw new Error("The primary worktree cannot be removed");
		const records = await this.refreshRegistry();
		const record = records.find((worktree) => worktree.id === id && this.ownsRecord(worktree));
		if (!record) throw new Error(`Unknown or missing worktree: ${id}`);
		const worktree = await this.gitWorktreeForPath(record.path);
		if (!worktree) throw new Error(`Worktree is missing: ${record.path}`);
		// Probed streaming: only the first entry matters, so listings that exceed any output cap
		// (every ignored file in a big repository) still run.
		const status = await firstOutputContent(worktree.path, [
			"status",
			"--porcelain=v1",
			"-z",
			"--untracked-files=all",
		]);
		if (status !== undefined)
			throw new Error(`Refusing to remove a worktree with uncommitted changes: ${record.path}`);
		// The branch created with the worktree dies with it, merged or not; the branch delete is
		// forced. The registry remembers that branch because the worktree's checked-out branch can
		// be switched by hand at any time. Legacy records have no remembered branch, so their
		// branches survive removal.
		if (!record.branch) return { path: worktree.path };
		// A non-zero status means the branch no longer resolves; there is nothing to delete.
		const resolves = await this.git(this.repoRoot, ["rev-parse", "--verify", `${record.branch}^{commit}`]);
		if (resolves.code !== 0) return { path: worktree.path };
		return { path: worktree.path, deletableBranch: record.branch };
	}

	private async ensureReady(): Promise<void> {
		this.readyPromise ??= this.initialize();
		await this.readyPromise;
	}

	private async initialize(): Promise<void> {
		const requested = await realpath(this.requestedRepoPath);
		const top = await this.git(requested, ["rev-parse", "--show-toplevel"]);
		if (top.code !== 0 || !top.stdout.trim()) throw new Error(`Not a Git worktree: ${this.requestedRepoPath}`);
		this.repoRoot = await realpath(top.stdout.trim());
		const common = await this.git(this.repoRoot, ["rev-parse", "--git-common-dir"]);
		if (common.code !== 0 || !common.stdout.trim()) throw new Error("Could not resolve the shared Git directory");
		this.gitCommonDir = await canonicalPath(resolve(this.repoRoot, common.stdout.trim()));
		this.registryPath = resolve(this.gitCommonDir, "vanora-worktrees.json");
		this.worktreeRoot = await canonicalPath(
			this.requestedWorktreeRoot ?? resolve(dirname(this.repoRoot), `${basename(this.repoRoot)}-worktrees`),
		);
		if (isWithin(this.repoRoot, this.worktreeRoot)) {
			throw new Error("Worktree root must be outside the primary worktree");
		}
		await this.readRegistry();
	}

	private async git(cwd: string, args: string[]): Promise<GitResult> {
		const result = await runGit(cwd, args);
		return result;
	}

	private async gitWorktrees(): Promise<GitWorktree[]> {
		const result = await this.git(this.repoRoot, ["worktree", "list", "--porcelain", "-z"]);
		if (result.code !== 0) throw new Error(`Could not list Git worktrees: ${result.stderr.trim()}`);
		return Promise.all(
			parseWorktreeList(result.stdout).map(async (worktree) => ({
				...worktree,
				path: await canonicalPath(worktree.path),
			})),
		);
	}

	private async gitWorktreeForPath(path: string): Promise<GitWorktree | undefined> {
		const key = pathKey(await canonicalPath(path));
		return (await this.gitWorktrees()).find((worktree) => pathKey(worktree.path) === key);
	}

	private async registrySnapshot(): Promise<{
		records: StoredWorktree[];
		worktreesByPath: Map<string, GitWorktree>;
	}> {
		return this.withLock(async () => {
			await this.ensureReady();
			const { records, worktrees } = await this.refreshRegistryEntries();
			return {
				records,
				worktreesByPath: new Map(worktrees.map((worktree) => [pathKey(worktree.path), worktree])),
			};
		});
	}

	private async resolveRecord(id: string): Promise<StoredWorktree | undefined> {
		const { records, worktreesByPath } = await this.registrySnapshot();
		const record = records.find((candidate) => candidate.id === id && this.ownsRecord(candidate));
		if (!record) return undefined;
		const worktree = worktreesByPath.get(pathKey(record.path));
		if (!worktree || worktree.prunable) return undefined;
		return record;
	}

	private async readWorktreeStatus(cwd: string, label: string): Promise<{ dirty: boolean; changedFiles: number }> {
		const status = await this.git(cwd, ["status", "--porcelain=v1", "-z", "--untracked-files=all"]);
		if (status.code !== 0) throw new Error(`Could not inspect worktree ${label}: ${status.stderr.trim()}`);
		return { dirty: status.stdout.length > 0, changedFiles: parseStatusEntries(status.stdout).length };
	}

	private async refreshRegistry(): Promise<StoredWorktree[]> {
		const { records } = await this.refreshRegistryEntries();
		return records;
	}

	private async refreshRegistryEntries(): Promise<{
		records: StoredWorktree[];
		worktrees: GitWorktree[];
	}> {
		const disk = await this.readRegistry();
		const recordsByPath = new Map(disk.map((record) => [pathKey(record.path), record]));
		const worktrees = await this.gitWorktrees();
		const records: StoredWorktree[] = [];
		for (const worktree of worktrees) {
			const primary = pathKey(worktree.path) === pathKey(this.repoRoot);
			if (primary) {
				records.push({ id: "root", name: "Primary worktree", path: worktree.path, createdAt: "" });
				continue;
			}
			const existing = recordsByPath.get(pathKey(worktree.path));
			if (!existing) {
				// Git worktrees created outside Vanora are external and stay invisible to sessions.
				continue;
			}
			if (!existing.sessionId) {
				// Legacy record from before session scoping: the first reading session claims it.
				existing.sessionId = this.sessionId;
			}
			existing.path = worktree.path;
			records.push(existing);
		}
		const oldContent = JSON.stringify({ version: 1, worktrees: disk });
		const newContent = JSON.stringify({ version: 1, worktrees: records });
		if (oldContent !== newContent) await this.writeRegistry(records);
		return { records, worktrees };
	}

	private ownsRecord(record: StoredWorktree): boolean {
		return record.id === "root" || record.sessionId === this.sessionId;
	}

	private async branchExists(branch: string): Promise<boolean> {
		const result = await this.git(this.repoRoot, ["rev-parse", "--verify", "--end-of-options", `${branch}^{commit}`]);
		return result.code === 0;
	}

	private async nextAvailableBranch(base: string): Promise<string> {
		if (!(await this.branchExists(base))) return base;
		for (let suffix = 2; suffix < 1000; suffix++) {
			const candidate = `${base}-${suffix}`;
			if (!(await this.branchExists(candidate))) return candidate;
		}
		throw new Error(`Could not find an available branch name for ${base}`);
	}

	private async readRegistry(): Promise<StoredWorktree[]> {
		try {
			const parsed = JSON.parse(await readFile(this.registryPath, "utf8")) as Partial<WorktreeRegistry>;
			if (parsed.version !== 1 || !Array.isArray(parsed.worktrees)) throw new Error("invalid registry format");
			return parsed.worktrees.map((record) => {
				if (
					typeof record !== "object" ||
					record === null ||
					typeof record.id !== "string" ||
					typeof record.name !== "string" ||
					typeof record.path !== "string" ||
					typeof record.createdAt !== "string" ||
					(record.baseRef !== undefined && typeof record.baseRef !== "string") ||
					(record.baseSha !== undefined && typeof record.baseSha !== "string") ||
					(record.sessionId !== undefined && typeof record.sessionId !== "string")
				) {
					throw new Error("invalid worktree record");
				}
				return record;
			});
		} catch (error) {
			if ((error as NodeJS.ErrnoException).code === "ENOENT") return [];
			throw new Error(
				`Could not read worktree registry ${this.registryPath}: ${error instanceof Error ? error.message : String(error)}`,
			);
		}
	}

	private async writeRegistry(records: StoredWorktree[]): Promise<void> {
		const tempPath = `${this.registryPath}.${randomUUID()}.tmp`;
		const registry: WorktreeRegistry = { version: 1, worktrees: records };
		try {
			await writeFile(tempPath, `${JSON.stringify(registry, null, 2)}\n`, { flag: "wx" });
			await rename(tempPath, this.registryPath);
		} catch (error) {
			throw new Error(`Could not save worktree registry: ${error instanceof Error ? error.message : String(error)}`);
		}
	}

	private resolveCreatePath(inputPath: string | undefined, defaultName: string): string {
		if (inputPath !== undefined) {
			if (!inputPath.trim() || inputPath.includes("\\") || isAbsolute(inputPath)) {
				throw new Error("Worktree path must be a relative path under the configured worktree root");
			}
			const parts = inputPath.split("/");
			if (parts.some((part) => !part || part === "." || part === "..")) {
				throw new Error("Worktree path must not contain empty, dot, or parent segments");
			}
		}
		const path = resolve(this.worktreeRoot, inputPath ?? defaultName);
		if (!isWithin(this.worktreeRoot, path) || path === this.worktreeRoot) {
			throw new Error("Worktree path must stay under the configured worktree root");
		}
		return path;
	}

	private async withLock<T>(operation: () => Promise<T>): Promise<T> {
		let release!: () => void;
		const previous = this.operationTail;
		this.operationTail = new Promise<void>((resolveLock) => {
			release = resolveLock;
		});
		await previous;
		try {
			return await operation();
		} finally {
			release();
		}
	}
}
