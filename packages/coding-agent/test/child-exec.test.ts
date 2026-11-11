import { execFileSync } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it, vi } from "vitest";
import { deniedReason, parseStatusFiles, runChildExec, runChildExecJobbed } from "../src/core/child-exec.ts";
import { getJob, setJobSessionDelivery } from "../src/core/jobs.ts";

describe("deniedReason", () => {
	it("refuses repository-changing git subcommands", () => {
		expect(deniedReason(["git", "push", "origin", "main"])).toContain("git push");
		expect(deniedReason(["git", "reset", "--hard"])).toContain("git reset");
		expect(deniedReason(["git", "clean", "-fd"])).toContain("git clean");
	});

	it("allows read-only git commands, including fetch", () => {
		expect(deniedReason(["git", "log", "-1"])).toBeUndefined();
		expect(deniedReason(["git", "diff", "--name-only"])).toBeUndefined();
		expect(deniedReason(["git", "fetch", "origin"])).toBeUndefined();
	});

	it("allows other executables and refuses an empty command", () => {
		expect(deniedReason(["node", "-v"])).toBeUndefined();
		expect(deniedReason([])).toBe("An empty command cannot run");
	});
});

describe("parseStatusFiles", () => {
	it("reads paths out of porcelain output, both sides of a rename", () => {
		expect(parseStatusFiles(" M src/a.ts\0?? src/b.ts\0R  src/new.ts\0src/old.ts\0 D gone.ts\0")).toEqual([
			"src/a.ts",
			"src/b.ts",
			"src/new.ts",
			"src/old.ts",
			"gone.ts",
		]);
	});
});

function repo(): string {
	const dir = mkdtempSync(join(tmpdir(), "child-exec-"));
	execFileSync("git", ["init", "-q"], { cwd: dir });
	execFileSync("git", ["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "init"], {
		cwd: dir,
	});
	writeFileSync(join(dir, "tracked.txt"), "before\n");
	execFileSync("git", ["add", "."], { cwd: dir });
	execFileSync("git", ["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "file"], { cwd: dir });
	return dir;
}

describe("runChildExec", () => {
	it("runs a read-only command and keeps the worktree clean", async () => {
		const dir = repo();
		try {
			const result = await runChildExec({ argv: ["git", "log", "-1", "--oneline"], cwd: dir });
			expect(result.exitCode).toBe(0);
			expect(result.changed).toEqual([]);
			expect(result.output.trim().length).toBeGreaterThan(0);
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("reverts what a writing command changed", async () => {
		const dir = repo();
		try {
			const result = await runChildExec({ argv: ["sh", "-c", "echo after > tracked.txt"], cwd: dir });
			expect(result.changed).toEqual(["tracked.txt"]);
			expect(execFileSync("cat", ["tracked.txt"], { cwd: dir, encoding: "utf8" })).toBe("before\n");
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("records but never reverts changes while a writer works in the same worktree", async () => {
		const dir = repo();
		const violations: { files: string[]; reverted: boolean }[] = [];
		try {
			// The worker's edit lands while the reviewer's command runs; undoing it would lose the worker's work.
			const result = await runChildExec({
				argv: ["sh", "-c", "echo worker > tracked.txt"],
				cwd: dir,
				writerLive: () => true,
				onViolation: (violation) => violations.push(violation),
			});
			expect(result).toMatchObject({ changed: ["tracked.txt"], reverted: false });
			expect(execFileSync("cat", ["tracked.txt"], { cwd: dir, encoding: "utf8" })).toBe("worker\n");
			expect(violations).toEqual([expect.objectContaining({ files: ["tracked.txt"], reverted: false })]);
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("refuses a denied command without running it", async () => {
		const dir = repo();
		try {
			const result = await runChildExec({ argv: ["git", "push"], cwd: dir });
			expect(result.refused).toContain("git push");
			expect(result.exitCode).toBeNull();
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("deletes files the command created and records the violation", async () => {
		const dir = repo();
		const violations: { command: string; files: string[] }[] = [];
		try {
			const result = await runChildExec({
				argv: ["sh", "-c", "mkdir -p out/deep && echo x > out/deep/new.txt && echo y > top.txt"],
				cwd: dir,
				onViolation: (violation) => violations.push(violation),
			});
			expect(result.changed).toEqual(["out/deep/new.txt", "top.txt"]);
			expect(existsSync(join(dir, "top.txt"))).toBe(false);
			expect(existsSync(join(dir, "out"))).toBe(false);
			expect(violations).toEqual([
				expect.objectContaining({
					command: expect.stringContaining("sh -c"),
					files: ["out/deep/new.txt", "top.txt"],
				}),
			]);
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("puts back an already-modified file the command wrote again, found by content hash", async () => {
		const dir = repo();
		try {
			writeFileSync(join(dir, "tracked.txt"), "worker edit\n");
			const result = await runChildExec({ argv: ["sh", "-c", "echo scout edit > tracked.txt"], cwd: dir });
			expect(result.changed).toEqual(["tracked.txt"]);
			expect(readFileSync(join(dir, "tracked.txt"), "utf8")).toBe("worker edit\n");
			const untouched = await runChildExec({ argv: ["cat", "tracked.txt"], cwd: dir });
			expect(untouched.changed).toEqual([]);
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("undoes a staged rename on both sides", async () => {
		const dir = repo();
		try {
			const result = await runChildExec({ argv: ["git", "mv", "tracked.txt", "moved.txt"], cwd: dir });
			expect(result.changed).toEqual(["moved.txt", "tracked.txt"]);
			expect(readFileSync(join(dir, "tracked.txt"), "utf8")).toBe("before\n");
			expect(existsSync(join(dir, "moved.txt"))).toBe(false);
			expect(execFileSync("git", ["status", "--porcelain"], { cwd: dir, encoding: "utf8" })).toBe("");
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("does not flag or rewrite a dirty file that a concurrent harness commit cleaned", async () => {
		const dir = repo();
		// The handshake files live outside the worktree, so the command itself changes nothing there.
		const signals = mkdtempSync(join(tmpdir(), "child-exec-signals-"));
		const violations: unknown[] = [];
		try {
			writeFileSync(join(dir, "tracked.txt"), "worker edit\n");
			const running = runChildExec({
				argv: ["sh", "-c", 'touch "$1/started"; while [ ! -f "$1/committed" ]; do sleep 0.05; done', "sh", signals],
				cwd: dir,
				onViolation: (violation) => violations.push(violation),
			});
			// While the reviewer's command runs, the worker succeeds and the harness commits its edit.
			await vi.waitFor(() => expect(existsSync(join(signals, "started"))).toBe(true));
			execFileSync("git", ["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-am", "worker"], {
				cwd: dir,
			});
			writeFileSync(join(signals, "committed"), "");
			const result = await running;
			expect(result.changed).toEqual([]);
			expect(violations).toEqual([]);
			expect(execFileSync("git", ["status", "--porcelain"], { cwd: dir, encoding: "utf8" })).toBe("");
			expect(readFileSync(join(dir, "tracked.txt"), "utf8")).toBe("worker edit\n");
		} finally {
			rmSync(dir, { recursive: true, force: true });
			rmSync(signals, { recursive: true, force: true });
		}
	});
});

describe("runChildExecJobbed", () => {
	it("delivers a settled foreground command inline without steering the session", async () => {
		const dir = repo();
		const steered: string[] = [];
		setJobSessionDelivery("session-a", (job) => steered.push(job.id));
		try {
			const result = await runChildExecJobbed({
				argv: ["git", "log", "-1", "--oneline"],
				cwd: dir,
				sessionId: "session-a",
			});
			if ("jobId" in result) throw new Error("expected an inline result");
			expect(result.exitCode).toBe(0);
			expect(result.changed).toEqual([]);
			expect(steered).toEqual([]);
			await vi.waitFor(() => expect(getJob("*")?.status).not.toBe("running"));
		} finally {
			setJobSessionDelivery("session-a", undefined);
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("converts a slow command to a running job and steers its settled result", async () => {
		const dir = repo();
		const steered: string[] = [];
		setJobSessionDelivery("session-b", (job) => steered.push(`${job.id}:${job.status}`));
		try {
			// The command outlives the five-second foreground limit, so the call returns a job and
			// the steer happens when the command exits on its own.
			const outcome = await runChildExecJobbed({
				argv: ["sleep", "6"],
				cwd: dir,
				sessionId: "session-b",
			});
			expect("jobId" in outcome ? outcome.jobId : undefined).toBeTruthy();
			const jobId = "jobId" in outcome ? outcome.jobId : "";
			expect("jobId" in outcome ? outcome.command : "").toContain("sleep");
			const job = await vi.waitFor(
				() => {
					const snapshot = getJob(jobId);
					if (!snapshot || snapshot.status === "running") throw new Error("not settled yet");
					return snapshot;
				},
				{ timeout: 10_000 },
			);
			expect(job.status).toBe("exited");
			expect(job.exitCode).toBe(0);
			expect(steered).toEqual([`${jobId}:exited`]);
		} finally {
			setJobSessionDelivery("session-b", undefined);
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("reverts a slow writing command before its job steers", async () => {
		const dir = repo();
		const steered: string[] = [];
		setJobSessionDelivery("session-c", (job) => steered.push(job.output));
		try {
			const outcome = await runChildExecJobbed({
				argv: ["sh", "-c", "echo after > tracked.txt; sleep 6"],
				cwd: dir,
				sessionId: "session-c",
			});
			expect("jobId" in outcome).toBe(true);
			const jobId = "jobId" in outcome ? outcome.jobId : "";
			const job = await vi.waitFor(
				() => {
					const snapshot = getJob(jobId);
					if (!snapshot || snapshot.status === "running") throw new Error("not settled yet");
					return snapshot;
				},
				{ timeout: 10_000 },
			);
			expect(job.output).toContain("[reverted: tracked.txt]");
			expect(execFileSync("cat", ["tracked.txt"], { cwd: dir, encoding: "utf8" })).toBe("before\n");
			expect(steered).toEqual([job.output]);
		} finally {
			setJobSessionDelivery("session-c", undefined);
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("refuses a denied command without starting a job", async () => {
		const dir = repo();
		try {
			const outcome = await runChildExecJobbed({ argv: ["git", "reset", "--hard"], cwd: dir });
			if (!("refused" in outcome)) throw new Error("expected a refused result");
			expect(outcome.refused).toContain("git reset");
			expect(outcome.exitCode).toBeNull();
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});
});
