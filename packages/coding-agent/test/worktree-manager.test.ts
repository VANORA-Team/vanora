import { spawnSync } from "node:child_process";
import { mkdir, mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { createWorktreeTool } from "../src/core/tools/worktree.ts";
import { WorktreeManager } from "../src/core/worktree-manager.ts";

let temporaryRoot: string | undefined;

function git(cwd: string, args: string[]): string {
	const result = spawnSync("git", ["-c", "commit.gpgsign=false", ...args], { cwd, encoding: "utf8", shell: false });
	if (result.status !== 0) throw new Error(result.stderr || `git ${args[0]} failed`);
	return result.stdout.trim();
}

function worktreeRoot(): string {
	return join(temporaryRoot as string, "worktrees");
}

function openManager(repo: string, sessionId: string): Promise<WorktreeManager> {
	return WorktreeManager.open({ repoPath: repo, worktreeRoot: worktreeRoot(), sessionId });
}

async function createRepository(): Promise<string> {
	temporaryRoot = await mkdtemp(join(tmpdir(), "vanora-worktree-test-"));
	const repo = join(temporaryRoot, "repo");
	git(temporaryRoot, ["init", "-b", "main", repo]);
	git(repo, ["config", "user.name", "Worktree Test"]);
	git(repo, ["config", "user.email", "worktree-test@example.invalid"]);
	git(repo, ["config", "commit.gpgsign", "false"]);
	await writeFile(join(repo, "shared.txt"), "base\n");
	await writeFile(join(repo, ".gitignore"), "ignored.txt\n");
	git(repo, ["add", "shared.txt", ".gitignore"]);
	git(repo, ["commit", "-m", "initial"]);
	return repo;
}

afterEach(async () => {
	if (temporaryRoot) await rm(temporaryRoot, { recursive: true, force: true });
	temporaryRoot = undefined;
});

describe("WorktreeManager", () => {
	it("creates stable, resolvable worktree refs and lists existing worktrees", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const created = await manager.create({ name: "Authentication module", branch: "agent/auth", baseRef: "HEAD" });

		expect(created.id).toMatch(/^wt-[0-9a-f]{8}$/);
		expect(created.branch).toBe("agent/auth");
		expect(created.path.startsWith(worktreeRoot())).toBe(true);
		expect(await manager.resolveWorktree(created.id)).toEqual({
			id: created.id,
			cwd: created.path,
			branch: created.branch,
		});
		expect(await manager.resolveWorktree("unknown")).toBeUndefined();
		expect((await manager.list()).map((worktree) => worktree.id)).toEqual(
			expect.arrayContaining(["root", created.id]),
		);

		const reopened = await openManager(repo, "session-a");
		expect(await reopened.resolveWorktree(created.id)).toEqual({
			id: created.id,
			cwd: created.path,
			branch: created.branch,
		});
		expect(JSON.parse(await readFile(join(repo, ".git", "vanora-worktrees.json"), "utf8")).worktrees).toHaveLength(2);
	});

	it("remembers a removed worktree's name for display", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const created = await manager.create({ name: "Remembered" });
		await manager.refreshNames();
		expect(manager.cachedName(created.id)).toBe("Remembered");
		await manager.remove(created.id);
		// Labels and activity lines name the removal, not "unnamed worktree".
		expect(manager.cachedName(created.id)).toBe("Remembered");
	});

	it("scopes worktrees to their owning session", async () => {
		const repo = await createRepository();
		const managerA = await openManager(repo, "session-a");
		const managerB = await openManager(repo, "session-b");
		const created = await managerA.create({ name: "Owned by A" });

		expect((await managerA.list()).map((worktree) => worktree.id)).toEqual(
			expect.arrayContaining(["root", created.id]),
		);
		expect((await managerB.list()).map((worktree) => worktree.id)).toEqual(["root"]);
		expect((await managerA.listCached()).map((worktree) => worktree.id)).toEqual(
			expect.arrayContaining(["root", created.id]),
		);
		expect((await managerB.listCached()).map((worktree) => worktree.id)).toEqual(["root"]);
		expect(await managerB.resolveWorktree(created.id)).toBeUndefined();
		await expect(managerB.inspect(created.id)).rejects.toThrow("Unknown or missing worktree");
		await expect(managerB.remove(created.id)).rejects.toThrow("Unknown or missing worktree");
		await expect(managerB.integrate(created.id, "root")).rejects.toThrow("unknown or missing");
		await expect(managerA.integrate("root", created.id)).resolves.toBeDefined();
	});

	it("claims legacy registry records without a sessionId for the first reader", async () => {
		const repo = await createRepository();
		const managerA = await openManager(repo, "session-a");
		const created = await managerA.create({ name: "Legacy" });
		const registryPath = join(repo, ".git", "vanora-worktrees.json");
		const registry = JSON.parse(await readFile(registryPath, "utf8")) as {
			version: 1;
			worktrees: Array<Record<string, unknown>>;
		};
		for (const record of registry.worktrees) delete record.sessionId;
		await writeFile(registryPath, `${JSON.stringify(registry, null, 2)}\n`);

		const managerB = await openManager(repo, "session-b");
		expect((await managerB.list()).map((worktree) => worktree.id)).toEqual(
			expect.arrayContaining(["root", created.id]),
		);
		const managerC = await openManager(repo, "session-c");
		expect((await managerC.list()).map((worktree) => worktree.id)).toEqual(["root"]);
		const persisted = JSON.parse(await readFile(registryPath, "utf8")) as {
			worktrees: Array<{ id: string; sessionId?: string }>;
		};
		expect(persisted.worktrees.find((record) => record.id === created.id)?.sessionId).toBe("session-b");
	});

	it("derives the default branch as vanora/<name> and suffixes collisions", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const first = await manager.create({ name: "Authentication module" });
		const second = await manager.create({ name: "Authentication module" });

		expect(first.branch).toBe("vanora/authentication-module");
		expect(second.branch).toBe("vanora/authentication-module-2");
		expect(first.id).not.toBe(second.id);
		expect(first.path).not.toBe(second.path);
	});

	it("serves cached statuses without blocking and warms them in the background", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const created = await manager.create({ name: "Dirty cache" });
		await writeFile(join(created.path, "shared.txt"), "changed\n");

		const cached = (await manager.listCached()).find((worktree) => worktree.id === created.id);
		expect(cached?.dirty).toBe(false);

		await manager.refreshStatuses();
		const warmed = (await manager.listCached()).find((worktree) => worktree.id === created.id);
		expect(warmed?.dirty).toBe(true);
	});

	it("reports accurate statuses from list() without a cache warm-up", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const created = await manager.create({ name: "Dirty listing" });
		await writeFile(join(created.path, "shared.txt"), "changed\n");

		const listed = (await manager.list()).find((worktree) => worktree.id === created.id);
		expect(listed).toMatchObject({ path: created.path, dirty: true });
	});

	it("resolves worktrees from metadata without touching the status cache", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const created = await manager.create({ name: "Metadata only" });

		await manager.refreshStatuses();
		await writeFile(join(created.path, "shared.txt"), "changed\n");

		expect(await manager.resolveWorktree(created.id)).toEqual({
			id: created.id,
			cwd: created.path,
			branch: created.branch,
		});
		// The cache still holds the pre-warm clean value because resolveWorktree is metadata-only.
		expect((await manager.listCached()).find((worktree) => worktree.id === created.id)?.dirty).toBe(false);

		const listed = (await manager.list()).find((worktree) => worktree.id === created.id);
		expect(listed).toMatchObject({ path: created.path, branch: created.branch, dirty: true });
	});

	it("does not list worktrees created outside Vanora", async () => {
		const repo = await createRepository();
		const externalPath = join(temporaryRoot as string, "external");
		await mkdir(externalPath, { recursive: true });
		git(repo, ["worktree", "add", "-b", "external-branch", "--", externalPath, "HEAD"]);

		const manager = await openManager(repo, "session-a");
		expect((await manager.list()).map((worktree) => worktree.id)).toEqual(["root"]);
	});

	it("rejects paths outside the configured root and refuses missing worktree refs", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");

		await expect(manager.create({ name: "escape", path: "../outside" })).rejects.toThrow("must not contain");
		await expect(
			manager.create({ name: "absolute", path: join(temporaryRoot as string, "outside") }),
		).rejects.toThrow("relative path under the configured worktree root");
		await expect(manager.inspect("missing")).rejects.toThrow("Unknown or missing worktree");
	});

	it("requires committed work before removal, ignores ignored files and deletes the merged branch", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const created = await manager.create({ name: "Storage" });
		await writeFile(join(created.path, "uncommitted.txt"), "keep me\n");
		await expect(manager.remove(created.id)).rejects.toThrow("uncommitted changes");
		const unusedTool = createWorktreeTool(manager, { isWorktreeInUse: () => false });
		await expect(
			unusedTool.execute("remove", { action: "remove", id: created.id }, undefined, undefined, undefined as never),
		).rejects.toThrow("uncommitted changes");

		// Ignored files (dependency directories in every real checkout) do not hold a deletion.
		await rm(join(created.path, "uncommitted.txt"));
		await writeFile(join(created.path, "ignored.txt"), "goes with the worktree\n");
		await writeFile(join(created.path, ".gitignore"), "ignored.txt\n");
		await manager.remove(created.id);
		expect(git(repo, ["branch", "--list", created.branch as string])).toBe("");
		expect(await manager.resolveWorktree(created.id)).toBeUndefined();
		await expect(manager.remove("root")).rejects.toThrow("primary worktree cannot be removed");
	});

	it("removes a worktree whose branch has commits merged nowhere else, deleting that branch", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const created = await manager.create({ name: "Feature" });
		await writeFile(join(created.path, "feature.txt"), "feature\n");
		git(created.path, ["add", "feature.txt"]);
		git(created.path, ["commit", "-m", "feature"]);
		// Deletion is the user's order; an unmerged branch is not a reason to refuse.
		await manager.remove(created.id);
		expect(git(repo, ["branch", "--list", created.branch as string])).toBe("");
		expect(await manager.resolveWorktree(created.id)).toBeUndefined();
	});

	it("deletes the branch it created, not the branch the worktree was switched to", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		git(repo, ["branch", "dev", "main"]);
		const created = await manager.create({ name: "Feature" });
		// A hand-held checkout inside the worktree must not change what removal deletes.
		git(created.path, ["checkout", "-q", "dev"]);
		await manager.remove(created.id);
		expect(git(repo, ["branch", "--list", "main"])).toContain("main");
		expect(git(repo, ["branch", "--list", "dev"])).toContain("dev");
		expect(git(repo, ["branch", "--list", created.branch as string])).toBe("");
	});

	it("rebases the selected target onto the source without creating a merge commit", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const feature = await manager.create({ name: "Feature" });
		await writeFile(join(feature.path, "feature.txt"), "feature\n");
		git(feature.path, ["add", "feature.txt"]);
		git(feature.path, ["commit", "-m", "feature"]);

		const result = await manager.integrate(feature.id, "root");
		expect(result.state).toBe("rebased");
		expect(await readFile(join(repo, "feature.txt"), "utf8")).toBe("feature\n");
		expect(git(repo, ["rev-parse", "HEAD"])).toBe(git(feature.path, ["rev-parse", "HEAD"]));
		expect(git(repo, ["rev-list", "--merges", "--count", "HEAD"])).toBe("0");
		expect(git(repo, ["status", "--porcelain"])).toBe("");
	});

	it("rebases multiple worktrees into one target in sequence", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const auth = await manager.create({ name: "Authentication" });
		const storage = await manager.create({ name: "Storage" });
		await writeFile(join(auth.path, "auth.txt"), "auth\n");
		git(auth.path, ["add", "auth.txt"]);
		git(auth.path, ["commit", "-m", "authentication"]);
		await writeFile(join(storage.path, "storage.txt"), "storage\n");
		git(storage.path, ["add", "storage.txt"]);
		git(storage.path, ["commit", "-m", "storage"]);

		const first = await manager.integrate(auth.id, "root");
		const second = await manager.integrate(storage.id, "root");
		expect(first).toMatchObject({ state: "rebased" });
		expect(second).toMatchObject({ state: "rebased" });
		expect(await readFile(join(repo, "auth.txt"), "utf8")).toBe("auth\n");
		expect(await readFile(join(repo, "storage.txt"), "utf8")).toBe("storage\n");
		expect(git(repo, ["status", "--porcelain"])).toBe("");
		expect(git(repo, ["rev-list", "--merges", "--count", "HEAD"])).toBe("0");
	});

	it("reports rebase conflicts in the target without changing the source", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const feature = await manager.create({ name: "Conflicting feature" });
		await writeFile(join(feature.path, "shared.txt"), "feature\n");
		git(feature.path, ["add", "shared.txt"]);
		git(feature.path, ["commit", "-m", "feature edit"]);

		await writeFile(join(repo, "shared.txt"), "main\n");
		git(repo, ["add", "shared.txt"]);
		git(repo, ["commit", "-m", "main edit"]);

		const result = await manager.integrate(feature.id, "root");
		expect(result.state).toBe("conflict");
		expect(result.message).toContain("shared.txt");
		expect(result.message).toContain(repo);
		expect(git(feature.path, ["status", "--porcelain"])).toBe("");
		expect(git(feature.path, ["rev-list", "--merges", "--count", "HEAD"])).toBe("0");
		expect(await readFile(join(feature.path, "shared.txt"), "utf8")).toBe("feature\n");
		expect(await readFile(join(repo, "shared.txt"), "utf8")).toContain("<<<<<<< HEAD");
	});

	it("integrates past untracked files that were never part of a commit", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const feature = await manager.create({ name: "With scratch notes" });
		// Scratch notes and reports the sessions keep untracked on purpose: a rebase does not need
		// them out of the way, only the tracked tree must be clean.
		await writeFile(join(repo, "design-record.md"), "notes\n");
		await writeFile(join(feature.path, "scratch.log"), "noise\n");
		await writeFile(join(feature.path, "feature.txt"), "feature\n");
		git(feature.path, ["add", "feature.txt"]);
		git(feature.path, ["commit", "-m", "feature edit"]);

		const result = await manager.integrate(feature.id, "root");
		expect(result.state).toBe("rebased");
		expect(await readFile(join(repo, "design-record.md"), "utf8")).toBe("notes\n");
		expect(await readFile(join(feature.path, "scratch.log"), "utf8")).toBe("noise\n");
	});

	it("recovers a conflicted rebase when asked: the branch sits on its source with markers, no rebase in progress", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const feature = await manager.create({ name: "Conflicting task" });
		await writeFile(join(feature.path, "shared.txt"), "feature\n");
		git(feature.path, ["add", "shared.txt"]);
		git(feature.path, ["commit", "-m", "feature edit"]);
		await writeFile(join(repo, "shared.txt"), "main\n");
		git(repo, ["add", "shared.txt"]);
		git(repo, ["commit", "-m", "main edit"]);

		// No agent may run `git rebase --continue`, so a lead's integration recovers on its own.
		const recovered = await manager.integrate("root", feature.id, { commitTitle: "Conflicting task" });
		expect(recovered.state).toBe("conflict");
		// The branch moved onto the source and HEAD is on the branch again: the half-done rebase
		// is gone, and the conflicted file keeps its markers for a worker to resolve.
		expect(git(feature.path, ["symbolic-ref", "--short", "HEAD"])).toBe(feature.branch);
		expect(git(feature.path, ["rev-parse", "HEAD"])).toBe(git(repo, ["rev-parse", "HEAD"]));
		expect(await readFile(join(feature.path, "shared.txt"), "utf8")).toContain("<<<<<<<");
	});

	it("refuses to commit inside a half-done rebase, and reapplies a conflicted branch as plain edits on the mainline", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const feature = await manager.create({ name: "Conflicting task" });
		await writeFile(join(feature.path, "shared.txt"), "feature\n");
		await writeFile(join(feature.path, "added.txt"), "new file\n");
		git(feature.path, ["add", "shared.txt", "added.txt"]);
		git(feature.path, ["commit", "-m", "feature edit"]);
		const featureHead = git(feature.path, ["rev-parse", "HEAD"]);
		await writeFile(join(repo, "shared.txt"), "main\n");
		git(repo, ["commit", "-am", "main edit"]);
		const mainHead = git(repo, ["rev-parse", "HEAD"]);

		const conflicted = await manager.integrate("root", feature.id);
		expect(conflicted.state).toBe("conflict");
		// Mid-rebase the HEAD is detached: a harness commit there would orphan the work.
		await writeFile(join(feature.path, "shared.txt"), "resolved\n");
		await expect(manager.commitAll(feature.id, "inside the rebase")).rejects.toThrow(/detached|rebase/);

		await manager.abortRebase(feature.id);
		expect(git(feature.path, ["rev-parse", "HEAD"])).toBe(featureHead);
		const { conflicts } = await manager.reapplyOnto(feature.id, mainHead);
		expect(conflicts).toEqual(["shared.txt"]);
		// The branch now sits on the mainline, nothing is in progress, the old head stays reachable.
		expect(git(feature.path, ["rev-parse", "HEAD"])).toBe(mainHead);
		expect(git(feature.path, ["rev-parse", `refs/vanora/reapplied/${feature.id}`])).toBe(featureHead);
		expect(await readFile(join(feature.path, "shared.txt"), "utf8")).toContain("<<<<<<<");
		expect(await readFile(join(feature.path, "added.txt"), "utf8")).toBe("new file\n");

		await writeFile(join(feature.path, "shared.txt"), "main and feature\n");
		const sha = await manager.commitAll(feature.id, "resolve the reapplied conflict");
		expect(sha).toBeDefined();
		expect(git(feature.path, ["symbolic-ref", "HEAD"])).toMatch(/^refs\/heads\//);
		expect(git(feature.path, ["rev-parse", "HEAD~1"])).toBe(mainHead);
		expect(git(feature.path, ["status", "--porcelain"])).toBe("");
		expect((await manager.integrate("root", feature.id)).state).toBe("already_integrated");
	});

	it("keeps tool output compact and refuses to remove a worktree assigned to an active task", async () => {
		const repo = await createRepository();
		const manager = await openManager(repo, "session-a");
		const worktree = await manager.create({ name: "Assigned task" });
		const tool = createWorktreeTool(manager, { isWorktreeInUse: (id) => id === worktree.id });

		const listed = await tool.execute("list", { action: "list" }, undefined, undefined, undefined as never);
		const listContent = listed.content[0];
		if (listContent.type !== "text") throw new Error("Expected compact text worktree output");
		expect(listContent.text).toContain(`[${worktree.id}]`);
		expect(listContent.text).not.toContain('{"');
		expect(listed.details).toMatchObject({
			worktrees: expect.arrayContaining([expect.objectContaining({ id: worktree.id })]),
		});
		await expect(
			tool.execute("remove", { action: "remove", id: worktree.id }, undefined, undefined, undefined as never),
		).rejects.toThrow("used by a running agent");
		await expect(
			tool.execute(
				"integrate",
				{ action: "integrate", sourceId: worktree.id, targetId: "root" },
				undefined,
				undefined,
				undefined as never,
			),
		).rejects.toThrow("active agent");
	});
});
