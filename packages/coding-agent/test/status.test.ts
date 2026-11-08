import { describe, expect, it } from "vitest";
import { buildStatus } from "../src/core/status.ts";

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
