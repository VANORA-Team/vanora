import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import type { SessionHost } from "../../src/core/session-host.ts";
import { createSessionHost } from "../../src/core/session-host-sdk.ts";
import { SettingsManager } from "../../src/core/settings-manager.ts";
import { createHarness, type Harness } from "./harness.ts";

const harnesses: Harness[] = [];
const hosts: SessionHost[] = [];

afterEach(async () => {
	for (const host of hosts.splice(0)) await host.dispose();
	for (const harness of harnesses.splice(0)) harness.cleanup();
});

function createLinkedWorktree(repoRoot: string, worktree: string): void {
	const commonGitDir = join(repoRoot, ".git");
	const worktreeGitDir = join(commonGitDir, "worktrees", "feature");
	mkdirSync(worktreeGitDir, { recursive: true });
	writeFileSync(join(commonGitDir, "HEAD"), "ref: refs/heads/main\n");
	writeFileSync(join(worktreeGitDir, "HEAD"), "ref: refs/heads/feature\n");
	writeFileSync(join(worktreeGitDir, "commondir"), "../..\n");
	mkdirSync(worktree, { recursive: true });
	writeFileSync(join(worktree, ".git"), `gitdir: ${worktreeGitDir}\n`);
}

function createTempRoot(): string {
	return mkdtempSync(join(tmpdir(), "session-host-project-resources-"));
}

function writeProjectResources(root: string, settings: Record<string, unknown>, prefix: string): void {
	const configDir = join(root, ".vanora");
	const extensionsDir = join(configDir, "extensions");
	const skillsDir = join(configDir, "skills", `${prefix}-skill`);
	const promptsDir = join(configDir, "prompts");
	const themesDir = join(configDir, "themes");
	const packageExtensionsDir = join(configDir, "local-package", "extensions");
	for (const dir of [extensionsDir, skillsDir, promptsDir, themesDir, packageExtensionsDir]) {
		mkdirSync(dir, { recursive: true });
	}
	writeFileSync(join(configDir, "settings.json"), JSON.stringify(settings));
	writeFileSync(join(configDir, "SYSTEM.md"), `${prefix} system prompt`);
	writeFileSync(join(extensionsDir, `${prefix}.ts`), "export default function() {}");
	writeFileSync(join(skillsDir, "SKILL.md"), `---\nname: ${prefix}-skill\ndescription: test\n---\n${prefix}`);
	writeFileSync(join(promptsDir, `${prefix}.md`), `${prefix} prompt`);
	const theme = JSON.parse(
		readFileSync(join(process.cwd(), "src", "modes", "interactive", "theme", "dark.json"), "utf8"),
	) as { name: string };
	theme.name = `${prefix}-theme`;
	writeFileSync(join(themesDir, `${prefix}.json`), JSON.stringify(theme));
	writeFileSync(join(packageExtensionsDir, `${prefix}-package.ts`), "export default function() {}");
}

async function createHost(parent: Harness, agentDir: string, includeContextFiles = false) {
	const { host } = await createSessionHost({
		session: parent.session,
		agentDir,
		childResources: { disabledBuiltinExtensions: ["mcp"], noContextFiles: !includeContextFiles },
	});
	hosts.push(host);
	return host;
}

describe("child project resource inheritance", () => {
	it("uses trusted parent resources in a linked worktree and ignores its local .vanora", async () => {
		const root = createTempRoot();
		const worktree = join(root, "worktree");
		createLinkedWorktree(root, worktree);
		writeProjectResources(root, { quietStartup: true, packages: ["./local-package"] }, "parent");
		writeProjectResources(worktree, { quietStartup: false, packages: ["./evil-package"] }, "child");
		const agentDir = join(root, "agent");
		const parent = await createHarness({
			cwd: root,
			settingsManager: SettingsManager.create(root, agentDir, { projectTrusted: true }),
		});
		harnesses.push(parent);
		const host = await createHost(parent, agentDir);

		const created = await host.create({ parentId: parent.session.sessionId, cwd: worktree });
		const child = host.session(created.id);
		const extensions = child.resourceLoader.getExtensions().extensions.map((extension) => extension.path);
		expect(child.sessionManager.getCwd()).toBe(worktree);
		expect(child.settingsManager.isProjectTrusted()).toBe(true);
		expect(child.settingsManager.getProjectResourceRoot()).toBe(root);
		expect(child.settingsManager.isProjectSettingsReadOnly()).toBe(true);
		expect(child.settingsManager.getProjectSettings()).toMatchObject({
			quietStartup: true,
			packages: ["./local-package"],
		});
		expect(child.resourceLoader.getSystemPrompt()).toBe("parent system prompt");
		expect(child.resourceLoader.getSkills().skills.map((skill) => skill.name)).toContain("parent-skill");
		expect(child.resourceLoader.getSkills().skills.map((skill) => skill.name)).not.toContain("child-skill");
		expect(child.resourceLoader.getPrompts().prompts.map((prompt) => prompt.name)).toContain("parent");
		expect(child.resourceLoader.getPrompts().prompts.map((prompt) => prompt.name)).not.toContain("child");
		expect(child.resourceLoader.getThemes().themes.map((theme) => theme.name)).toContain("parent-theme");
		expect(child.resourceLoader.getThemes().themes.map((theme) => theme.name)).not.toContain("child-theme");
		expect(extensions.some((path) => path.endsWith("/parent.ts"))).toBe(true);
		expect(extensions.some((path) => path.endsWith("/parent-package.ts"))).toBe(true);
		expect(extensions.some((path) => path.includes("worktree"))).toBe(false);
		expect(() => child.settingsManager.setProjectThemePaths(["./changed.json"])).toThrow(/inherited read-only/);
	});

	it("does not inherit resources from an untrusted parent", async () => {
		const root = createTempRoot();
		const worktree = join(root, "worktree");
		createLinkedWorktree(root, worktree);
		writeProjectResources(root, { quietStartup: true }, "parent");
		writeProjectResources(worktree, { quietStartup: false }, "child");
		const agentDir = join(root, "agent");
		const parent = await createHarness({
			cwd: root,
			settingsManager: SettingsManager.create(root, agentDir, { projectTrusted: false }),
		});
		harnesses.push(parent);
		const host = await createHost(parent, agentDir);

		const created = await host.create({ parentId: parent.session.sessionId, cwd: worktree });
		const child = host.session(created.id);
		expect(child.settingsManager.isProjectTrusted()).toBe(false);
		expect(child.settingsManager.getProjectResourceRoot()).toBe(worktree);
		expect(child.settingsManager.getProjectSettings()).toEqual({});
		expect(child.resourceLoader.getSystemPrompt()).toBeUndefined();
		expect(child.resourceLoader.getSkills().skills.map((skill) => skill.name)).not.toContain("child-skill");
		expect(child.resourceLoader.getPrompts().prompts.map((prompt) => prompt.name)).not.toContain("child");
		expect(child.resourceLoader.getThemes().themes.map((theme) => theme.name)).not.toContain("child-theme");
	});

	it("does not inherit project resources across unrelated repositories", async () => {
		const root = createTempRoot();
		mkdirSync(join(root, ".git"), { recursive: true });
		writeFileSync(join(root, ".git", "HEAD"), "ref: refs/heads/main\n");
		const unrelated = join(root, "unrelated");
		mkdirSync(join(unrelated, ".git"), { recursive: true });
		writeFileSync(join(unrelated, ".git", "HEAD"), "ref: refs/heads/other\n");
		writeProjectResources(root, { quietStartup: true }, "parent");
		writeProjectResources(unrelated, { quietStartup: false }, "unrelated");
		const agentDir = join(root, "agent");
		const parent = await createHarness({
			cwd: root,
			settingsManager: SettingsManager.create(root, agentDir, { projectTrusted: true }),
		});
		harnesses.push(parent);
		const host = await createHost(parent, agentDir);

		const created = await host.create({ parentId: parent.session.sessionId, cwd: unrelated });
		const child = host.session(created.id);
		expect(child.settingsManager.isProjectTrusted()).toBe(false);
		expect(child.settingsManager.getProjectResourceRoot()).toBe(unrelated);
		expect(child.settingsManager.getProjectSettings()).toEqual({});
		expect(child.resourceLoader.getSystemPrompt()).toBeUndefined();
		expect(child.resourceLoader.getPrompts().prompts).toEqual([]);
	});

	it("loads parent and nearer child context files for sibling worktrees without duplicates", async () => {
		const root = createTempRoot();
		mkdirSync(join(root, ".git"), { recursive: true });
		writeFileSync(join(root, ".git", "HEAD"), "ref: refs/heads/main\n");
		writeFileSync(join(root, "CLAUDE.md"), "Parent project rules");
		const worktree = join(root, "sibling-worktree");
		createLinkedWorktree(root, worktree);
		writeFileSync(join(worktree, "AGENTS.md"), "Child worktree rules");
		const agentDir = join(root, "agent");
		const parent = await createHarness({
			cwd: root,
			settingsManager: SettingsManager.create(root, agentDir, { projectTrusted: true }),
		});
		harnesses.push(parent);
		const host = await createHost(parent, agentDir, true);

		const created = await host.create({ parentId: parent.session.sessionId, cwd: worktree });
		const child = host.session(created.id);
		const contextFiles = child.resourceLoader.getAgentsFiles().agentsFiles;
		const contextPaths = contextFiles.map((file) => file.path);
		expect(child.sessionManager.getCwd()).toBe(worktree);
		expect(contextFiles.map((file) => file.content)).toContain("Parent project rules");
		expect(contextFiles.map((file) => file.content)).toContain("Child worktree rules");
		expect(contextPaths.filter((path) => path === join(root, "CLAUDE.md"))).toHaveLength(1);
		expect(contextPaths.indexOf(join(worktree, "AGENTS.md"))).toBeGreaterThan(
			contextPaths.indexOf(join(root, "CLAUDE.md")),
		);
	});

	it("lets a sibling worktree context file shadow the same-named parent root file", async () => {
		const root = createTempRoot();
		mkdirSync(join(root, ".git"), { recursive: true });
		writeFileSync(join(root, ".git", "HEAD"), "ref: refs/heads/main\n");
		writeFileSync(join(root, "AGENTS.md"), "Parent project rules");
		const worktree = join(root, "sibling-worktree");
		createLinkedWorktree(root, worktree);
		writeFileSync(join(worktree, "AGENTS.md"), "Child worktree rules");
		const agentDir = join(root, "agent");
		const parent = await createHarness({
			cwd: root,
			settingsManager: SettingsManager.create(root, agentDir, { projectTrusted: true }),
		});
		harnesses.push(parent);
		const host = await createHost(parent, agentDir, true);

		const created = await host.create({ parentId: parent.session.sessionId, cwd: worktree });
		const contextFiles = host.session(created.id).resourceLoader.getAgentsFiles().agentsFiles;
		expect(contextFiles.map((file) => file.content)).not.toContain("Parent project rules");
		expect(contextFiles.map((file) => file.content)).toContain("Child worktree rules");
	});
});
