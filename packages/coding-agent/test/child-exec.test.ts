import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { deniedReason, parseStatusFiles, runChildExec } from "../src/core/child-exec.ts";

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
	it("reads paths out of porcelain output", () => {
		expect(parseStatusFiles(" M src/a.ts\0?? src/b.ts\0")).toEqual(["src/a.ts", "src/b.ts"]);
	});
});

describe("runChildExec", () => {
	function repo(): string {
		const dir = mkdtempSync(join(tmpdir(), "child-exec-"));
		execFileSync("git", ["init", "-q"], { cwd: dir });
		execFileSync(
			"git",
			["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "--allow-empty", "-m", "init"],
			{
				cwd: dir,
			},
		);
		writeFileSync(join(dir, "tracked.txt"), "before\n");
		execFileSync("git", ["add", "."], { cwd: dir });
		execFileSync("git", ["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "file"], { cwd: dir });
		return dir;
	}

	it("runs a read-only command and keeps the worktree clean", () => {
		const dir = repo();
		try {
			const result = runChildExec({ argv: ["git", "log", "-1", "--oneline"], cwd: dir });
			expect(result.exitCode).toBe(0);
			expect(result.changed).toEqual([]);
			expect(result.output.trim().length).toBeGreaterThan(0);
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("reverts what a writing command changed", () => {
		const dir = repo();
		try {
			const result = runChildExec({ argv: ["sh", "-c", "echo after > tracked.txt"], cwd: dir });
			expect(result.changed).toEqual(["tracked.txt"]);
			expect(execFileSync("cat", ["tracked.txt"], { cwd: dir, encoding: "utf8" })).toBe("before\n");
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("refuses a denied command without running it", () => {
		const dir = repo();
		try {
			const result = runChildExec({ argv: ["git", "push"], cwd: dir });
			expect(result.refused).toContain("git push");
			expect(result.exitCode).toBeNull();
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});
});
