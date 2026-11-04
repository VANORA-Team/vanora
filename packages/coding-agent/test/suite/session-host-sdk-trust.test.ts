import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import type { SessionHost } from "../../src/core/session-host.ts";
import { createSessionHost } from "../../src/core/session-host-sdk.ts";
import { SessionManager } from "../../src/core/session-manager.ts";
import { createHarness, type Harness } from "./harness.ts";

const harnesses: Harness[] = [];
const hosts: SessionHost[] = [];

afterEach(async () => {
	for (const host of hosts.splice(0)) await host.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

describe("session host project trust", () => {
	it("inherits trusted project resources across linked worktrees only", async () => {
		const storage = await createHarness();
		harnesses.push(storage);
		const parentRepo = join(storage.tempDir, "parent-repo");
		mkdirSync(join(parentRepo, ".git"), { recursive: true });
		writeFileSync(join(parentRepo, ".git", "HEAD"), "ref: refs/heads/main\n");
		mkdirSync(join(parentRepo, ".vanora"), { recursive: true });
		writeFileSync(join(parentRepo, ".vanora", "settings.json"), JSON.stringify({ defaultTools: ["read"] }));
		writeFileSync(join(parentRepo, ".vanora", "SYSTEM.md"), "main checkout prompt");

		const linkedWorktree = join(storage.tempDir, "linked-worktree");
		const worktreeGitDir = join(parentRepo, ".git", "worktrees", "linked");
		mkdirSync(worktreeGitDir, { recursive: true });
		writeFileSync(join(worktreeGitDir, "HEAD"), "ref: refs/heads/feature\n");
		writeFileSync(join(worktreeGitDir, "commondir"), "../..\n");
		mkdirSync(linkedWorktree, { recursive: true });
		writeFileSync(join(linkedWorktree, ".git"), `gitdir: ${worktreeGitDir}\n`);
		writeFileSync(join(worktreeGitDir, "gitdir"), join(linkedWorktree, ".git"));
		mkdirSync(join(linkedWorktree, ".vanora"), { recursive: true });
		writeFileSync(join(linkedWorktree, ".vanora", "settings.json"), JSON.stringify({ defaultTools: ["todo"] }));
		writeFileSync(join(linkedWorktree, ".vanora", "SYSTEM.md"), "linked worktree prompt");

		const unrelatedRepo = join(storage.tempDir, "unrelated-repo");
		mkdirSync(join(unrelatedRepo, ".git"), { recursive: true });
		writeFileSync(join(unrelatedRepo, ".git", "HEAD"), "ref: refs/heads/main\n");
		mkdirSync(join(unrelatedRepo, ".vanora"), { recursive: true });
		writeFileSync(join(unrelatedRepo, ".vanora", "settings.json"), JSON.stringify({ defaultTools: ["bash"] }));
		writeFileSync(join(unrelatedRepo, ".vanora", "SYSTEM.md"), "unrelated repo prompt");

		const parent = await createHarness({ sessionManager: SessionManager.inMemory(parentRepo) });
		harnesses.push(parent);
		parent.settingsManager.setProjectTrusted(true);
		const { host } = await createSessionHost({
			session: parent.session,
			agentDir: join(storage.tempDir, "agent"),
			childResources: {
				noExtensions: true,
				noSkills: true,
				noPromptTemplates: true,
				noThemes: true,
				noContextFiles: true,
			},
		});
		hosts.push(host);

		const trustedChild = await host.create({ parentId: parent.session.sessionId, cwd: linkedWorktree, tools: [] });
		const trustedSession = host.session(trustedChild.id);
		expect(trustedSession.settingsManager.isProjectTrusted()).toBe(true);
		expect(trustedSession.settingsManager.getProjectSettings()).toMatchObject({ defaultTools: ["read"] });
		expect(trustedSession.resourceLoader.getSystemPrompt()).toBe("main checkout prompt");
		await host.close(trustedChild.id);

		parent.settingsManager.setProjectTrusted(false);
		const untrustedChild = await host.create({
			parentId: parent.session.sessionId,
			cwd: linkedWorktree,
			tools: [],
		});
		const untrustedSession = host.session(untrustedChild.id);
		expect(untrustedSession.settingsManager.isProjectTrusted()).toBe(false);
		expect(untrustedSession.settingsManager.getProjectSettings()).toEqual({});
		expect(untrustedSession.resourceLoader.getSystemPrompt()).toBeUndefined();
		await host.close(untrustedChild.id);

		parent.settingsManager.setProjectTrusted(true);
		const unrelatedChild = await host.create({
			parentId: parent.session.sessionId,
			cwd: unrelatedRepo,
			tools: [],
		});
		const unrelatedSession = host.session(unrelatedChild.id);
		expect(unrelatedSession.settingsManager.isProjectTrusted()).toBe(false);
		expect(unrelatedSession.settingsManager.getProjectSettings()).toEqual({});
		expect(unrelatedSession.resourceLoader.getSystemPrompt()).toBeUndefined();
	});
});
