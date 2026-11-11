import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import {
	buildStatus,
	evaluateStatus,
	formatStatus,
	readStatusFiles,
	removeStatusFile,
	type StatusInput,
	statusExitCode,
	writeStatusFile,
} from "../src/core/status.ts";

const ready: StatusInput = { health: { runtime: "ready", scheduler: "ready" }, awaitingSetup: false };

function report(sessionId: string, input: StatusInput, at = 1_000, pid = 100) {
	return buildStatus(input, { pid, sessionId, now: at, heartbeatMs: 1_000 });
}

function withDir(run: (dir: string) => void): void {
	const dir = mkdtempSync(join(tmpdir(), "vanora-status-"));
	try {
		run(dir);
	} finally {
		rmSync(dir, { recursive: true, force: true });
	}
}

describe("statusExitCode", () => {
	it("exits 0 when every part is ready or paused", () => {
		expect(statusExitCode({ health: { scheduler: "ready", jobs: "paused" }, awaitingSetup: false })).toBe(0);
	});

	it("exits 1 when the runtime itself failed", () => {
		expect(statusExitCode({ health: { runtime: "error", jobs: "error" }, awaitingSetup: true })).toBe(1);
	});

	it("exits 2 when another part failed", () => {
		expect(statusExitCode({ health: { runtime: "ready", children: "error" }, awaitingSetup: true })).toBe(2);
	});

	it("exits 3 while waiting for a model or credentials", () => {
		expect(statusExitCode({ ...ready, awaitingSetup: true })).toBe(3);
	});
});

describe("evaluateStatus", () => {
	const alive = () => true;

	it("exits 1 when no session reports", () => {
		expect(evaluateStatus([], { now: 0, isAlive: alive }).exitCode).toBe(1);
	});

	it("exits 1 with no live process when the only writer is gone, and lists its report as stale", () => {
		const status = evaluateStatus([{ path: "s1.json", report: report("s1", ready, 1_000, 4242) }], {
			now: 1_500,
			isAlive: (pid) => pid !== 4242,
		});
		expect(status.exitCode).toBe(1);
		expect(status.sessions).toEqual([]);
		expect(status.stale[0]).toMatchObject({ path: "s1.json", problem: "process 4242 is not running" });
		expect(formatStatus(status, "text", 1_500)).toBe(
			[
				"exit 1",
				"no live process reports status",
				"stale report s1.json (session s1): process 4242 is not running; safe to delete",
				"",
			].join("\n"),
		);
	});

	it("does not let a crashed session's report fail a healthy live one", () => {
		const status = evaluateStatus(
			[
				{ path: "crashed.json", report: report("crashed", ready, 1_000, 4242) },
				{ path: "live.json", report: report("live", ready, 1_000) },
			],
			{ now: 1_500, isAlive: (pid) => pid !== 4242 },
		);
		expect(status.exitCode).toBe(0);
		expect(status.sessions.map((session) => session.path)).toEqual(["live.json"]);
		expect(status.stale.map((session) => session.path)).toEqual(["crashed.json"]);
	});

	it("exits 1 when the heartbeat went stale", () => {
		const status = evaluateStatus([{ path: "s1.json", report: report("s1", ready, 1_000) }], {
			now: 10_000,
			isAlive: alive,
		});
		expect(status.exitCode).toBe(1);
		expect(status.sessions[0]?.problem).toContain("heartbeat stale");
	});

	it("takes the worst code across sessions: a broken part outranks waiting for setup", () => {
		const status = evaluateStatus(
			[
				{ path: "a.json", report: report("a", { ...ready, awaitingSetup: true }) },
				{ path: "b.json", report: report("b", { ...ready, health: { runtime: "ready", jobs: "error" } }) },
				{ path: "c.json", report: report("c", ready) },
			],
			{ now: 1_500, isAlive: alive },
		);
		expect(status.sessions.map((session) => session.exitCode)).toEqual([3, 2, 0]);
		expect(status.exitCode).toBe(2);
	});

	it("exits 1 for an unreadable report", () => {
		expect(evaluateStatus([{ path: "broken.json" }], { now: 0, isAlive: alive }).exitCode).toBe(1);
	});
});

describe("formatStatus", () => {
	it("renders where things are stuck", () => {
		const status = evaluateStatus(
			[
				{
					path: "s1.json",
					report: report("s1", {
						...ready,
						facts: [
							{
								kind: "silent",
								subject: "st-1",
								taskId: "t-1",
								detail: "last action: tool started (bash) 5m ago",
								since: 0,
								collectedAt: 1_000,
								source: "progress",
							},
						],
					}),
				},
			],
			{ now: 1_000, isAlive: () => true },
		);
		expect(formatStatus(status, "text", 300_000)).toBe(
			[
				"exit 0",
				"session s1 (pid 100): exit 0",
				"  health: runtime=ready scheduler=ready",
				"  stuck? silent st-1 (task t-1): last action: tool started (bash) 5m ago — since 5m ago, progress",
				"",
			].join("\n"),
		);
	});

	it("renders JSON for scripts", () => {
		const status = evaluateStatus([], { now: 0, isAlive: () => true });
		expect(JSON.parse(formatStatus(status, "json"))).toMatchObject({ exitCode: 1, sessions: [] });
	});
});

describe("status files", () => {
	it("keeps one file per session so concurrent sessions do not clobber each other", () => {
		withDir((dir) => {
			writeStatusFile(dir, report("s1", ready));
			writeStatusFile(dir, report("s2", { ...ready, awaitingSetup: true }));
			const files = readStatusFiles(dir);
			expect(files.map((file) => file.report?.sessionId)).toEqual(["s1", "s2"]);
			removeStatusFile(dir, "s1");
			expect(readStatusFiles(dir).map((file) => file.report?.sessionId)).toEqual(["s2"]);
		});
	});

	it("reports an unreadable file and never throws on an unusable directory", () => {
		withDir((dir) => {
			writeStatusFile(dir, report("s1", ready));
			writeFileSync(join(dir, "status", "s1.json"), "{", "utf8");
			expect(readStatusFiles(dir)).toEqual([{ path: join(dir, "status", "s1.json") }]);
			expect(() => writeStatusFile("/dev/null/agent", report("s1", ready))).not.toThrow();
			expect(readStatusFiles(join(dir, "missing"))).toEqual([]);
		});
	});
});
