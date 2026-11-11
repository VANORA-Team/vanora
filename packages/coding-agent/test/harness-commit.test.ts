import { spawnSync } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { commitTaskWork, settleWorkerSubtask } from "../src/core/harness-commit.ts";
import { TaskStore } from "../src/core/task-store.ts";
import { WorktreeManager } from "../src/core/worktree-manager.ts";

let temporaryRoot: string | undefined;

function git(cwd: string, args: string[]): string {
	const result = spawnSync("git", ["-c", "commit.gpgsign=false", ...args], { cwd, encoding: "utf8", shell: false });
	if (result.status !== 0) throw new Error(result.stderr || `git ${args[0]} failed`);
	return result.stdout.trim();
}

async function setup() {
	temporaryRoot = await mkdtemp(join(tmpdir(), "vanora-harness-commit-"));
	const repo = join(temporaryRoot, "repo");
	git(temporaryRoot, ["init", "-b", "main", repo]);
	git(repo, ["config", "user.name", "Harness Test"]);
	git(repo, ["config", "user.email", "harness-test@example.invalid"]);
	git(repo, ["config", "commit.gpgsign", "false"]);
	await writeFile(join(repo, "app.ts"), "export const a = 1;\n");
	git(repo, ["add", "app.ts"]);
	git(repo, ["commit", "-m", "initial"]);
	const manager = await WorktreeManager.open({
		repoPath: repo,
		worktreeRoot: join(temporaryRoot, "worktrees"),
		sessionId: "session-a",
	});
	const worktree = await manager.create({ name: "Save button" });
	const store = new TaskStore();
	const request = store.addRequest("把按钮改成 Save，不要动 vendor/ 目录");
	const task = store.addTask({
		requestId: request.id,
		title: "保存按钮",
		prohibitions: [{ quote: "不要动 vendor/ 目录", paths: ["vendor/"] }],
	});
	store.setTaskWorktree(task.id, worktree.id);
	const worker = store.addSubtask({ taskId: task.id, role: "worker", worktreeId: worktree.id });
	store.moveSubtask(worker.id, "running");
	store.moveSubtask(worker.id, "succeeded");
	return { repo, manager, worktree, store, task, worker };
}

afterEach(async () => {
	if (temporaryRoot) await rm(temporaryRoot, { recursive: true, force: true });
	temporaryRoot = undefined;
});

describe("settleWorkerSubtask", () => {
	it("commits a succeeded worker's changes on the task branch with the repository's message convention", async () => {
		const { manager, worktree, store, worker } = await setup();
		await writeFile(join(worktree.path, "app.ts"), "export const a = 2;\n");
		await writeFile(join(worktree.path, "new.ts"), "export const b = 1;\n");
		const notes = await settleWorkerSubtask({
			store,
			worktrees: manager,
			subtaskId: worker.id,
			objective: "把按钮文案改成 Save",
		});
		expect(notes).toEqual([]);
		const recorded = store.requireSubtask(worker.id).commit;
		expect(recorded?.sha).toBe(git(worktree.path, ["rev-parse", "HEAD"]));
		expect(git(worktree.path, ["log", "-1", "--format=%B"])).toBe(
			`feat(task): 保存按钮 — 把按钮文案改成 Save\n\nsubtask ${worker.id} attempt 1`,
		);
		expect(git(worktree.path, ["status", "--porcelain"])).toBe("");
		expect(await manager.diffFiles(worktree.id, await manager.mergeBase("root", worktree.id))).toEqual([
			"app.ts",
			"new.ts",
		]);
	});

	it("makes no commit when nothing changed", async () => {
		const { manager, worktree, store, worker } = await setup();
		const head = git(worktree.path, ["rev-parse", "HEAD"]);
		expect(await settleWorkerSubtask({ store, worktrees: manager, subtaskId: worker.id, objective: "x" })).toEqual(
			[],
		);
		expect(git(worktree.path, ["rev-parse", "HEAD"])).toBe(head);
		expect(store.requireSubtask(worker.id).commit).toBeUndefined();
	});

	it("records a failed commit on the subtask and reports it for the lead", async () => {
		const { manager, worktree, store, worker } = await setup();
		await writeFile(join(worktree.path, "app.ts"), "export const a = 3;\n");
		const notes = await settleWorkerSubtask({
			store,
			worktrees: {
				changedFiles: (id) => manager.changedFiles(id),
				commitAll: async () => {
					throw new Error("pre-commit hook failed");
				},
			},
			subtaskId: worker.id,
			objective: "x",
		});
		expect(store.requireSubtask(worker.id).commit).toMatchObject({ attempt: 1, error: "pre-commit hook failed" });
		expect(notes.join("\n")).toContain("pre-commit hook failed");
	});

	it("records out-of-bounds changes: another task's lease and the user's prohibition, and still commits", async () => {
		const { manager, worktree, store, task, worker } = await setup();
		const other = store.addTask({ requestId: task.requestId, title: "另一件" });
		store.setExpectation(other.id, { outcome: "o", done: [{ claim: "c", check: "manual" }], assumptions: ["a"] }, [
			"shared.ts",
		]);
		await writeFile(join(worktree.path, "shared.ts"), "x\n");
		await writeFile(join(worktree.path, "app.ts"), "export const a = 4;\n");
		await mkdir(join(worktree.path, "vendor", "lib"), { recursive: true });
		await writeFile(join(worktree.path, "vendor", "lib", "x.js"), "z\n");
		const notes = await settleWorkerSubtask({ store, worktrees: manager, subtaskId: worker.id, objective: "x" });
		const violations = store.requireSubtask(worker.id).boundViolations ?? [];
		expect(violations).toEqual([
			expect.objectContaining({ criterion: "lease", taskId: other.id, files: ["shared.ts"] }),
			expect.objectContaining({
				criterion: "prohibition",
				quote: "不要动 vendor/ 目录",
				files: ["vendor/lib/x.js"],
			}),
		]);
		expect(notes).toHaveLength(2);
		expect(store.requireSubtask(worker.id).commit?.sha).toBeTruthy();
		expect(await readFile(join(worktree.path, "app.ts"), "utf8")).toBe("export const a = 4;\n");
	});
});

describe("WorktreeManager SHA baselines", () => {
	it("records the base commit and integrates by SHA", async () => {
		const { repo, manager, worktree } = await setup();
		const registry = JSON.parse(
			await readFile(join(git(repo, ["rev-parse", "--absolute-git-dir"]), "vanora-worktrees.json"), "utf8"),
		) as { worktrees: { id: string; baseSha?: string }[] };
		const mainHead = git(repo, ["rev-parse", "HEAD"]);
		expect(registry.worktrees.find((record) => record.id === worktree.id)?.baseSha).toBe(mainHead);
		await writeFile(join(repo, "main.ts"), "m\n");
		git(repo, ["add", "main.ts"]);
		git(repo, ["commit", "-m", "mainline moves"]);
		const movedMain = git(repo, ["rev-parse", "HEAD"]);
		const integrated = await manager.integrate("root", worktree.id);
		expect(integrated).toMatchObject({ state: "rebased", sourceSha: movedMain });
		expect(await manager.mergeBase("root", worktree.id)).toBe(movedMain);
	});
});

describe("commitTaskWork", () => {
	it("commits what a stopped task left so the branch HEAD a successor reads carries it", async () => {
		const { manager, worktree, store, task } = await setup();
		const before = await manager.headCommit(worktree.id);
		await writeFile(join(worktree.path, "app.ts"), "export const a = 5;\n");
		expect(await commitTaskWork({ store, worktrees: manager, taskId: task.id, reason: "预期变更" })).toEqual([]);
		const after = await manager.headCommit(worktree.id);
		expect(after).not.toBe(before);
		expect(git(worktree.path, ["show", `${after}:app.ts`])).toBe("export const a = 5;");
		expect(git(worktree.path, ["status", "--porcelain"])).toBe("");
	});
});

describe("WorktreeManager removal checks", () => {
	it("names the refusal without removing anything", async () => {
		const { manager, worktree } = await setup();
		await writeFile(join(worktree.path, "app.ts"), "export const a = 6;\n");
		await expect(manager.assertRemovable(worktree.id)).rejects.toThrow(/uncommitted changes/);
		expect((await manager.list()).some((item) => item.id === worktree.id)).toBe(true);
	});
});
