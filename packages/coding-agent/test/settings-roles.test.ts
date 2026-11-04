import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "fs";
import { tmpdir } from "os";
import { join } from "path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { SettingsManager } from "../src/core/settings-manager.ts";

describe("SettingsManager roles", () => {
	let testDir: string;
	let agentDir: string;
	let projectDir: string;
	let settingsPath: string;

	beforeEach(() => {
		testDir = mkdtempSync(join(tmpdir(), "pi-settings-roles-"));
		agentDir = join(testDir, "agent");
		projectDir = join(testDir, "project");
		settingsPath = join(agentDir, "settings.json");
		mkdirSync(agentDir, { recursive: true });
		mkdirSync(projectDir, { recursive: true });
	});

	afterEach(() => {
		if (existsSync(testDir)) {
			rmSync(testDir, { recursive: true, force: true });
		}
	});

	it("does not copy project role values into global settings when editing another field", async () => {
		const projectSettingsDir = join(projectDir, ".vanora");
		mkdirSync(projectSettingsDir, { recursive: true });
		writeFileSync(
			join(projectSettingsDir, "settings.json"),
			JSON.stringify({ roles: { worker: { model: "anthropic/claude-opus" } } }),
		);

		const manager = SettingsManager.create(projectDir, agentDir);
		expect(manager.getRoleConfig("worker")).toEqual({ model: "anthropic/claude-opus" });

		manager.setRoleConfig("worker", { thinkingLevel: "high" });
		await manager.flush();

		expect(manager.getRoleConfig("worker")).toEqual({ model: "anthropic/claude-opus", thinkingLevel: "high" });
		const saved = JSON.parse(readFileSync(settingsPath, "utf-8"));
		expect(saved.roles.worker).toEqual({ thinkingLevel: "high" });
	});

	it("keeps thinkingLevel when setting only a model", async () => {
		const manager = SettingsManager.create(projectDir, agentDir);
		manager.setRoleConfig("worker", { thinkingLevel: "high" });
		manager.setRoleConfig("worker", { model: "anthropic/claude-sonnet" });
		await manager.flush();

		expect(manager.getRoleConfig("worker")).toEqual({
			model: "anthropic/claude-sonnet",
			thinkingLevel: "high",
		});
		const saved = JSON.parse(readFileSync(settingsPath, "utf-8"));
		expect(saved.roles.worker).toEqual({
			model: "anthropic/claude-sonnet",
			thinkingLevel: "high",
		});
	});

	it("keeps model when setting only a thinking level", async () => {
		const manager = SettingsManager.create(projectDir, agentDir);
		manager.setRoleConfig("worker", { model: "anthropic/claude-sonnet" });
		manager.setRoleConfig("worker", { thinkingLevel: "low" });
		await manager.flush();

		expect(manager.getRoleConfig("worker")).toEqual({
			model: "anthropic/claude-sonnet",
			thinkingLevel: "low",
		});
		const saved = JSON.parse(readFileSync(settingsPath, "utf-8"));
		expect(saved.roles.worker).toEqual({
			model: "anthropic/claude-sonnet",
			thinkingLevel: "low",
		});
	});

	it("clearRoleField removes one field and then the whole role entry", async () => {
		const manager = SettingsManager.create(projectDir, agentDir);
		manager.setRoleConfig("worker", { model: "anthropic/claude-sonnet", thinkingLevel: "high" });

		manager.clearRoleField("worker", "thinkingLevel");
		await manager.flush();
		expect(manager.getRoleConfig("worker")).toEqual({ model: "anthropic/claude-sonnet" });

		manager.clearRoleField("worker", "model");
		await manager.flush();
		expect(manager.getRoleConfig("worker")).toBeUndefined();
		const saved = JSON.parse(readFileSync(settingsPath, "utf-8"));
		expect(saved.roles).toBeUndefined();
	});

	it("clearRoleConfig removes the role and drops the empty roles object", async () => {
		const manager = SettingsManager.create(projectDir, agentDir);
		manager.setRoleConfig("scout", { model: "anthropic/claude-haiku" });
		manager.setRoleConfig("worker", { thinkingLevel: "high" });

		manager.clearRoleConfig("scout");
		await manager.flush();
		expect(manager.getRoleConfig("scout")).toBeUndefined();
		expect(manager.getRoleConfig("worker")).toEqual({ thinkingLevel: "high" });
		let saved = JSON.parse(readFileSync(settingsPath, "utf-8"));
		expect(saved.roles).toEqual({ worker: { thinkingLevel: "high" } });

		manager.clearRoleConfig("worker");
		await manager.flush();
		expect(manager.getRoleConfig("worker")).toBeUndefined();
		saved = JSON.parse(readFileSync(settingsPath, "utf-8"));
		expect(saved.roles).toBeUndefined();
	});

	it("persists role values across manager instances", async () => {
		const first = SettingsManager.create(projectDir, agentDir);
		first.setRoleConfig("reviewer", { model: "anthropic/claude-opus", thinkingLevel: "high" });
		await first.flush();

		const second = SettingsManager.create(projectDir, agentDir);
		expect(second.getRoleConfig("reviewer")).toEqual({
			model: "anthropic/claude-opus",
			thinkingLevel: "high",
		});
		expect(second.getSettings().roles).toEqual({
			reviewer: { model: "anthropic/claude-opus", thinkingLevel: "high" },
		});
	});

	it("round-trips getRoleConfig for each role", async () => {
		const manager = SettingsManager.create(projectDir, agentDir);
		manager.setRoleConfig("scout", { model: "anthropic/claude-haiku" });
		manager.setRoleConfig("planner", { thinkingLevel: "xhigh" });
		manager.setRoleConfig("worker", { model: "anthropic/claude-sonnet", thinkingLevel: "low" });
		await manager.flush();

		expect(manager.getRoleConfig("scout")).toEqual({ model: "anthropic/claude-haiku" });
		expect(manager.getRoleConfig("planner")).toEqual({ thinkingLevel: "xhigh" });
		expect(manager.getRoleConfig("worker")).toEqual({
			model: "anthropic/claude-sonnet",
			thinkingLevel: "low",
		});
		expect(manager.getRoleConfig("reviewer")).toBeUndefined();
	});
});
