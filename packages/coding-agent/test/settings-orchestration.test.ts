import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { SettingsManager } from "../src/core/settings-manager.ts";

describe("SettingsManager enableOrchestration", () => {
	let testDir: string;
	let agentDir: string;
	let projectDir: string;
	let settingsPath: string;
	let projectSettingsPath: string;

	function writeGlobalSettings(settings: Record<string, unknown>): void {
		writeFileSync(settingsPath, JSON.stringify(settings));
	}

	function writeProjectSettings(settings: Record<string, unknown>): void {
		mkdirSync(join(projectDir, ".vanora"), { recursive: true });
		writeFileSync(projectSettingsPath, JSON.stringify(settings));
	}

	function readSavedGlobalSettings(): Record<string, unknown> {
		return JSON.parse(readFileSync(settingsPath, "utf-8"));
	}

	beforeEach(() => {
		testDir = mkdtempSync(join(tmpdir(), "pi-settings-orchestration-"));
		agentDir = join(testDir, "agent");
		projectDir = join(testDir, "project");
		settingsPath = join(agentDir, "settings.json");
		projectSettingsPath = join(projectDir, ".vanora", "settings.json");
		mkdirSync(agentDir, { recursive: true });
		mkdirSync(projectDir, { recursive: true });
	});

	afterEach(() => {
		if (existsSync(testDir)) {
			rmSync(testDir, { recursive: true, force: true });
		}
	});

	it("defaults to true when neither settings file sets it", () => {
		const manager = SettingsManager.create(projectDir, agentDir);
		expect(manager.getEnableOrchestration()).toBe(true);
	});

	it("writes false to global settings and preserves unrelated keys", async () => {
		writeGlobalSettings({ quietStartup: true });

		const manager = SettingsManager.create(projectDir, agentDir);
		manager.setEnableOrchestration(false);
		await manager.flush();

		expect(manager.getEnableOrchestration()).toBe(false);
		expect(readSavedGlobalSettings()).toEqual({ quietStartup: true, enableOrchestration: false });
	});

	it("ignores a trusted project false while the global setting is unset", () => {
		writeProjectSettings({ enableOrchestration: false });

		const manager = SettingsManager.create(projectDir, agentDir);
		// The project value is loaded into the merged view, so a merged-view getter would return false here.
		expect(manager.getSettings().enableOrchestration).toBe(false);
		expect(manager.getEnableOrchestration()).toBe(true);
	});

	it("keeps a global false ahead of a project true", () => {
		writeGlobalSettings({ enableOrchestration: false });
		writeProjectSettings({ enableOrchestration: true });

		const manager = SettingsManager.create(projectDir, agentDir);
		expect(manager.getSettings().enableOrchestration).toBe(true);
		expect(manager.getEnableOrchestration()).toBe(false);
	});

	it("ignores a project value when the project is untrusted", () => {
		writeProjectSettings({ enableOrchestration: false });

		const manager = SettingsManager.create(projectDir, agentDir, { projectTrusted: false });
		expect(manager.getSettings().enableOrchestration).toBeUndefined();
		expect(manager.getEnableOrchestration()).toBe(true);
	});

	it("reverts to true through the global setter", async () => {
		const manager = SettingsManager.create(projectDir, agentDir);
		manager.setEnableOrchestration(false);
		await manager.flush();
		expect(manager.getEnableOrchestration()).toBe(false);

		manager.setEnableOrchestration(true);
		await manager.flush();
		expect(manager.getEnableOrchestration()).toBe(true);
		expect(readSavedGlobalSettings()).toEqual({ enableOrchestration: true });
	});
});
