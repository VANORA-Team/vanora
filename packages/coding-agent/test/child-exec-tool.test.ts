import { execFileSync } from "node:child_process";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import { createChildExecTool } from "../src/core/tools/child-exec.ts";

function repo(): string {
	const dir = mkdtempSync(join(tmpdir(), "child-exec-tool-"));
	execFileSync("git", ["init", "-q"], { cwd: dir });
	writeFileSync(join(dir, "tracked.txt"), "before\n");
	execFileSync("git", ["add", "."], { cwd: dir });
	execFileSync("git", ["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "init"], { cwd: dir });
	return dir;
}

describe("child_exec tool", () => {
	it("returns the output of a read-only command", async () => {
		const dir = repo();
		try {
			const tool = createChildExecTool(dir);
			const result = (await tool.execute(
				"call",
				{ argv: ["git", "log", "-1", "--oneline"] },
				undefined,
				undefined,
				undefined as never,
			)) as {
				content: { text: string }[];
				isError?: boolean;
			};
			expect(result.isError).toBeUndefined();
			expect(result.content[0]?.text.trim().length).toBeGreaterThan(0);
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("reports a refused command as an error", async () => {
		const dir = repo();
		try {
			const tool = createChildExecTool(dir);
			const result = (await tool.execute(
				"call",
				{ argv: ["git", "push"] },
				undefined,
				undefined,
				undefined as never,
			)) as {
				content: { text: string }[];
				isError?: boolean;
			};
			expect(result.isError).toBe(true);
			expect(result.content[0]?.text).toContain("refused");
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});

	it("hands back a job id for a command still running after the foreground limit", async () => {
		const dir = repo();
		try {
			const tool = createChildExecTool(dir);
			const outcome = (await tool.execute(
				"call",
				{ argv: ["sleep", "6"] },
				undefined,
				undefined,
				undefined as never,
			)) as { content: { text: string }[]; isError?: boolean; details?: unknown };
			expect(outcome.isError).toBeUndefined();
			expect(outcome.content[0]?.text).toContain("still running");
			expect(outcome.content[0]?.text).toContain("sleep 6");
			expect(outcome.details).toMatchObject({ jobId: expect.any(String), command: expect.any(String) });
		} finally {
			rmSync(dir, { recursive: true, force: true });
		}
	});
});
