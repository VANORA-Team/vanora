import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { buildStatus, formatStatus, readStatusFile, writeStatusFile } from "../src/core/status.ts";

describe("buildStatus", () => {
	it("exits 0 when every part is ready or paused", () => {
		expect(buildStatus({ health: { scheduler: "ready", jobs: "paused" } }).exitCode).toBe(0);
	});

	it("exits 1 when the runtime itself failed", () => {
		expect(buildStatus({ health: { runtime: "error", scheduler: "ready" } }).exitCode).toBe(1);
	});

	it("exits 2 when another part failed", () => {
		expect(buildStatus({ health: { runtime: "ready", jobs: "error" } }).exitCode).toBe(2);
	});

	it("exits 3 while every part is still starting", () => {
		expect(buildStatus({ health: { runtime: "starting", scheduler: "starting" } }).exitCode).toBe(3);
	});

	it("separates dead subtasks from long-silent ones, longest silence first", () => {
		const report = buildStatus({
			health: { runtime: "ready" },
			progress: [
				{ subtaskId: "s1", silentMs: 2_000, alive: true, attempt: 1 },
				{ subtaskId: "s2", silentMs: 9_000, alive: true, attempt: 2 },
				{ subtaskId: "s3", silentMs: 5_000, alive: false, attempt: 1 },
			],
		});
		expect(report.dead).toEqual([{ subtaskId: "s3", silentMs: 5_000 }]);
		expect(report.silent).toEqual([
			{ subtaskId: "s2", silentMs: 9_000, attempt: 2 },
			{ subtaskId: "s1", silentMs: 2_000, attempt: 1 },
		]);
	});
});

describe("formatStatus", () => {
	const report = buildStatus({
		health: { scheduler: "ready", jobs: "error" },
		progress: [
			{ subtaskId: "s1", silentMs: 2_000, alive: true, attempt: 1 },
			{ subtaskId: "s2", silentMs: 0, alive: false, attempt: 3 },
		],
	});

	it("renders the exit code, health, dead and silent subtasks", () => {
		expect(formatStatus(report)).toBe(
			"exit 2\nhealth: jobs=error scheduler=ready\ndead: s2 (silent 0s)\nsilent: s1 2s (attempt 1)\n",
		);
	});

	it("renders JSON for scripts", () => {
		expect(JSON.parse(formatStatus(report, "json"))).toMatchObject({ exitCode: 2 });
	});
});

describe("status file", () => {
	it("writes and reads a report under the given directory", () => {
		const dir = mkdtempSync(join(tmpdir(), "vanora-status-"));
		try {
			const report = buildStatus({ health: { scheduler: "ready" } });
			const path = writeStatusFile(dir, report);
			expect(path.endsWith("status.json")).toBe(true);
			expect(readStatusFile(dir)).toMatchObject({ exitCode: 0, health: { scheduler: "ready" } });
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("creates the directory and never throws when the path is unusable", () => {
		const dir = mkdtempSync(join(tmpdir(), "vanora-status-new-"));
		try {
			const nested = join(dir, "missing", "agent");
			expect(writeStatusFile(nested, buildStatus({ health: { scheduler: "ready" } }))).toContain("status.json");
			expect(readStatusFile(nested)).toMatchObject({ exitCode: 0 });
			// A path that cannot be created is ignored instead of breaking scheduling.
			expect(() => writeStatusFile("/dev/null/agent", buildStatus({ health: {} }))).not.toThrow();
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("returns undefined when no report exists", () => {
		const dir = mkdtempSync(join(tmpdir(), "vanora-status-empty-"));
		try {
			expect(readStatusFile(dir)).toBeUndefined();
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});
});
