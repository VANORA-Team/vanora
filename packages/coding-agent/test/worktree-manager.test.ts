import { spawnSync } from "node:child_process";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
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
		const manager = await WorktreeManager.open({
			repoPath: repo,
			worktreeRoot: join(temporaryRoot as string, "worktrees"),
		});
		const created = await manager.create({ name: "Authentication module", branch: "agent/auth", baseRef: "HEAD" });

		expect(created.id).toMatch(/^wt-[0-9a-f]{8}$/);
		expect(created.branch).toBe("agent/auth");
		expect(created.path.startsWith(join(temporaryRoot as string, "worktrees"))).toBe(true);
		expect(await manager.resolveWorktree(created.id)).toEqual({ id: created.id, cwd: created.path });
		expect(await manager.resolveWorktree("unknown")).toBeUndefined();
		expect((await manager.list()).map((worktree) => worktree.id)).toEqual(
			expect.arrayContaining(["root", created.id]),
		);

		const reopened = await WorktreeManager.open({
			repoPath: repo,
			worktreeRoot: join(temporaryRoot as string, "worktrees"),
		});
		expect(await reopened.resolveWorktree(created.id)).toEqual({ id: created.id, cwd: created.path });
		expect(JSON.parse(await readFile(join(repo, ".git", "vanora-worktrees.json"), "utf8")).worktrees).toHaveLength(2);
	});

	it("rejects paths outside the configured root and refuses missing worktree refs", async () => {
		const repo = await createRepository();
		const manager = await WorktreeManager.open({
			repoPath: repo,
			worktreeRoot: join(temporaryRoot as string, "worktrees"),
		});

		await expect(manager.create({ name: "escape", path: "../outside" })).rejects.toThrow("must not contain");
		await expect(
			manager.create({ name: "absolute", path: join(temporaryRoot as string, "outside") }),
		).rejects.toThrow("relative path under the configured worktree root");
		await expect(manager.inspect("missing")).rejects.toThrow("Unknown or missing worktree");
	});

	it("requires clean worktrees before removal and leaves the branch intact", async () => {
		const repo = await createRepository();
		const manager = await WorktreeManager.open({
			repoPath: repo,
			worktreeRoot: join(temporaryRoot as string, "worktrees"),
		});
		const created = await manager.create({ name: "Storage" });
		await writeFile(join(created.path, "uncommitted.txt"), "keep me\n");
		await expect(manager.remove(created.id)).rejects.toThrow("uncommitted changes");

		await rm(join(created.path, "uncommitted.txt"));
		await writeFile(join(created.path, "ignored.txt"), "keep this too\n");
		await expect(manager.remove(created.id)).rejects.toThrow("containing ignored files");
		expect(await readFile(join(created.path, "ignored.txt"), "utf8")).toBe("keep this too\n");
		await rm(join(created.path, "ignored.txt"));
		await manager.remove(created.id);
		expect(git(repo, ["branch", "--list", created.branch as string])).toContain(created.branch);
		expect(await manager.resolveWorktree(created.id)).toBeUndefined();
		await expect(manager.remove("root")).rejects.toThrow("primary worktree cannot be removed");
	});

	it("rebases the selected target onto the source without creating a merge commit", async () => {
		const repo = await createRepository();
		const manager = await WorktreeManager.open({
			repoPath: repo,
			worktreeRoot: join(temporaryRoot as string, "worktrees"),
		});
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
		const manager = await WorktreeManager.open({
			repoPath: repo,
			worktreeRoot: join(temporaryRoot as string, "worktrees"),
		});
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
		const manager = await WorktreeManager.open({
			repoPath: repo,
			worktreeRoot: join(temporaryRoot as string, "worktrees"),
		});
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

	it("keeps tool output compact and refuses to remove a worktree assigned to an active task", async () => {
		const repo = await createRepository();
		const manager = await WorktreeManager.open({
			repoPath: repo,
			worktreeRoot: join(temporaryRoot as string, "worktrees"),
		});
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
