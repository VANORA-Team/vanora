import { EventEmitter } from "node:events";
import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { PassThrough } from "node:stream";
import { describe, expect, it, vi } from "vitest";
import { createValidationTool } from "../src/core/tools/validation.ts";

const repoRoot = new URL("../../..", import.meta.url).pathname;

type Tool = ReturnType<typeof createValidationTool>;
type Params = Parameters<Tool["execute"]>[1];

function call(tool: Tool, params: Params, signal?: AbortSignal) {
	return tool.execute("test", params, signal, undefined, undefined as never);
}

function fakeProcess() {
	const process = new EventEmitter() as EventEmitter & {
		pid: number;
		stdout: PassThrough;
		stderr: PassThrough;
		kill: ReturnType<typeof vi.fn>;
	};
	process.pid = 123;
	process.stdout = new PassThrough();
	process.stderr = new PassThrough();
	process.kill = vi.fn();
	return process;
}

describe("controlled validation tool", () => {
	it("keeps the allowlisted check profile non-writing while preserving the normal write-enabled check", () => {
		const scripts = JSON.parse(readFileSync(resolve(repoRoot, "package.json"), "utf8")).scripts as Record<
			string,
			string
		>;
		expect(scripts.check).toContain("scripts/biome-check.mjs --write");
		expect(scripts["check:readonly"]).toContain("scripts/biome-check.mjs &&");
		expect(scripts["check:readonly"]).not.toContain("--write");
		expect(scripts["check:readonly"]).toContain("tsc --noEmit");
	});

	it("runs only the fixed diff-check profile without a shell", async () => {
		const calls: Array<{
			executable: string;
			args: string[];
			options: { shell: boolean; cwd: string; env: NodeJS.ProcessEnv };
		}> = [];
		const tool = createValidationTool(repoRoot, {
			spawnProcess: ((executable: string, args: readonly string[], options: object) => {
				calls.push({
					executable,
					args: [...args],
					options: options as { shell: boolean; cwd: string; env: NodeJS.ProcessEnv },
				});
				const child = fakeProcess();
				queueMicrotask(() => child.emit("close", 0));
				return child as never;
			}) as never,
		});
		const result = await call(tool, { profile: "diff-check" });
		expect(calls).toHaveLength(1);
		expect(calls[0]).toMatchObject({ executable: "git", args: ["diff", "--check"], options: { shell: false } });
		expect(calls[0].options.cwd).toBe(repoRoot.replace(/\/$/, ""));
		const details = JSON.parse(result.content[0].type === "text" ? result.content[0].text : "{}");
		expect(details).toMatchObject({
			executionId: "test",
			profile: "diff-check",
			cwd: repoRoot.replace(/\/$/, ""),
			argv: ["git", "diff", "--check"],
			termination: "exited",
			cleanupStatus: "not_needed",
			exitCode: 0,
			truncated: false,
		});
	});

	it("maps check and a single approved test file to fixed argument vectors", async () => {
		const calls: Array<{ executable: string; args: string[]; options: { cwd: string; env: NodeJS.ProcessEnv } }> = [];
		const tool = createValidationTool(repoRoot, {
			spawnProcess: ((
				executable: string,
				args: readonly string[],
				options: { cwd: string; env: NodeJS.ProcessEnv },
			) => {
				calls.push({ executable, args: [...args], options });
				const child = fakeProcess();
				queueMicrotask(() => child.emit("close", 0));
				return child as never;
			}) as never,
		});
		await call(tool, { profile: "check" });
		await call(tool, { profile: "test", testFile: "packages/coding-agent/test/validation.test.ts" });
		expect(calls[0]).toMatchObject({ executable: "npm", args: ["run", "check:readonly"] });
		expect(calls[1].options.cwd).toBe(resolve(repoRoot, "packages/coding-agent"));
		expect(calls[1].executable).toBe(process.execPath);
		expect(calls[1].args.slice(1)).toEqual([
			"--run",
			resolve(repoRoot, "packages/coding-agent/test/validation.test.ts"),
		]);
		expect(calls[0].options.cwd).toBe(repoRoot.replace(/\/$/, ""));
	});

	it("passes only the explicit non-secret subprocess environment allowlist", async () => {
		vi.stubEnv("DATABASE_URL", "postgres://user:password@example.invalid/db");
		vi.stubEnv("NODE_OPTIONS", "--require ./untrusted.js");
		vi.stubEnv("npm_config_registry", "https://token:secret@example.invalid");
		vi.stubEnv("CUSTOM_API_CREDENTIAL", "private-value");
		try {
			let capturedEnv: NodeJS.ProcessEnv | undefined;
			const tool = createValidationTool(repoRoot, {
				spawnProcess: ((_executable: string, _args: readonly string[], options: { env: NodeJS.ProcessEnv }) => {
					capturedEnv = options.env;
					const child = fakeProcess();
					queueMicrotask(() => child.emit("close", 0));
					return child as never;
				}) as never,
			});
			await call(tool, { profile: "check" });
			expect(capturedEnv?.PATH).toBe(process.env.PATH);
			expect(capturedEnv?.DATABASE_URL).toBeUndefined();
			expect(capturedEnv?.NODE_OPTIONS).toBeUndefined();
			expect(capturedEnv?.npm_config_registry).toBeUndefined();
			expect(capturedEnv?.CUSTOM_API_CREDENTIAL).toBeUndefined();
		} finally {
			vi.unstubAllEnvs();
		}
	});

	it("rejects arbitrary profiles, extra parameters, and traversal paths", async () => {
		const tool = createValidationTool(repoRoot);
		await expect(call(tool, { profile: "bash" } as never)).rejects.toThrow();
		await expect(
			call(tool, { profile: "bash", testFile: "packages/coding-agent/test/validation.test.ts" } as never),
		).rejects.toThrow("Unknown validation profile");
		await expect(
			call(tool, { profile: "diff-check", testFile: "packages/coding-agent/test/a.test.ts" }),
		).rejects.toThrow("does not accept testFile");
		await expect(
			call(tool, { profile: "test", testFile: "packages/coding-agent/test/../../../../tmp/a.test.ts" }),
		).rejects.toThrow("normalized repo-relative");
		await expect(
			call(tool, { profile: "test", testFile: "packages/coding-agent/src/not-a-test.ts" }),
		).rejects.toThrow("approved package test directory");
	});

	it("times out and terminates the process tree", async () => {
		vi.useFakeTimers();
		try {
			const child = fakeProcess();
			const killTree = vi.fn((): undefined => {
				child.emit("close", null, "SIGTERM");
				return undefined;
			});
			let spawned!: () => void;
			const didSpawn = new Promise<void>((resolve) => {
				spawned = resolve;
			});
			const tool = createValidationTool(repoRoot, {
				spawnProcess: (() => {
					spawned();
					return child;
				}) as never,
				killTree,
			});
			const pending = call(tool, { profile: "diff-check" });
			await didSpawn;
			await vi.advanceTimersByTimeAsync(300_000);
			const result = await pending;
			expect(JSON.parse(result.content[0].type === "text" ? result.content[0].text : "{}")).toMatchObject({
				termination: "timed_out",
				exitCode: null,
			});
			expect(killTree).toHaveBeenCalledWith(123);
			expect(JSON.parse(result.content[0].type === "text" ? result.content[0].text : "{}")).toMatchObject({
				cleanupStatus: "child_closed",
			});
		} finally {
			vi.useRealTimers();
		}
	});

	it.each(["timeout", "abort"] as const)(
		"settles with unconfirmed cleanup after a tree-kill request that never closes (%s)",
		async (reason) => {
			vi.useFakeTimers();
			try {
				const child = fakeProcess();
				const killTree = vi.fn(() => true);
				let spawned!: () => void;
				const didSpawn = new Promise<void>((resolve) => {
					spawned = resolve;
				});
				const tool = createValidationTool(repoRoot, {
					spawnProcess: (() => {
						spawned();
						return child;
					}) as never,
					killTree,
				});
				const controller = new AbortController();
				let settled = false;
				const pending = call(tool, { profile: "diff-check" }, controller.signal).then((result) => {
					settled = true;
					return result;
				});
				await didSpawn;
				child.stdout.write("partial output before cancellation");
				if (reason === "timeout") await vi.advanceTimersByTimeAsync(300_000);
				else controller.abort();
				expect(killTree).toHaveBeenCalledWith(123);
				expect(settled).toBe(false);
				await vi.advanceTimersByTimeAsync(4_999);
				expect(settled).toBe(false);
				await vi.advanceTimersByTimeAsync(1);
				const result = await pending;
				const details = JSON.parse(result.content[0].type === "text" ? result.content[0].text : "{}");
				expect(details).toMatchObject({
					termination: reason === "timeout" ? "timed_out" : "aborted",
					cleanupStatus: "unconfirmed",
					output: "partial output before cancellation",
					error: expect.stringContaining("5000ms cleanup grace"),
				});
				expect(child.kill).toHaveBeenCalledTimes(1);
				expect(child.kill).toHaveBeenCalledWith("SIGKILL");
			} finally {
				vi.useRealTimers();
			}
		},
	);

	it("falls back after tree-kill failure and reports unconfirmed cleanup if fallback also fails", async () => {
		const child = fakeProcess();
		const killTree = vi.fn(() => {
			throw new Error("tree termination failed");
		});
		child.kill.mockImplementation(() => {
			child.emit("close", null, "SIGKILL");
			return true;
		});
		let spawned!: () => void;
		const didSpawn = new Promise<void>((resolve) => {
			spawned = resolve;
		});
		const tool = createValidationTool(repoRoot, {
			spawnProcess: (() => {
				spawned();
				return child;
			}) as never,
			killTree,
		});
		const controller = new AbortController();
		const pending = call(tool, { profile: "diff-check" }, controller.signal);
		await didSpawn;
		controller.abort();
		const result = await pending;
		const details = JSON.parse(result.content[0].type === "text" ? result.content[0].text : "{}");
		expect(details).toMatchObject({
			termination: "aborted",
			cleanupStatus: "child_closed",
			output: "",
		});
		expect(details.error).toContain("tree termination failed");
		expect(child.kill).toHaveBeenCalledWith("SIGKILL");
		expect(killTree).toHaveBeenCalledWith(123);

		const unkillable = fakeProcess();
		unkillable.kill.mockImplementation(() => false);
		let spawnFailedChild!: () => void;
		const failedChildSpawned = new Promise<void>((resolve) => {
			spawnFailedChild = resolve;
		});
		const failedTool = createValidationTool(repoRoot, {
			spawnProcess: (() => {
				spawnFailedChild();
				return unkillable;
			}) as never,
			killTree: () => {
				throw new Error("tree termination failed");
			},
		});
		const failedController = new AbortController();
		const unconfirmed = call(failedTool, { profile: "diff-check" }, failedController.signal);
		await failedChildSpawned;
		failedController.abort();
		const failed = await unconfirmed;
		expect(JSON.parse(failed.content[0].type === "text" ? failed.content[0].text : "{}")).toMatchObject({
			termination: "termination_failed",
			cleanupStatus: "unconfirmed",
			error: expect.stringContaining("Direct child kill was not accepted"),
		});
	});

	it("terminates on abort and caps captured output", async () => {
		const child = fakeProcess();
		const killTree = vi.fn((): undefined => {
			child.emit("close", null, "SIGTERM");
			return undefined;
		});
		let spawned!: () => void;
		const didSpawn = new Promise<void>((resolve) => {
			spawned = resolve;
		});
		const tool = createValidationTool(repoRoot, {
			spawnProcess: (() => {
				spawned();
				return child;
			}) as never,
			killTree,
		});
		const controller = new AbortController();
		const aborted = call(tool, { profile: "diff-check" }, controller.signal);
		await didSpawn;
		controller.abort();
		const abortResult = await aborted;
		expect(JSON.parse(abortResult.content[0].type === "text" ? abortResult.content[0].text : "{}")).toMatchObject({
			termination: "aborted",
			exitCode: null,
		});
		expect(killTree).toHaveBeenCalledWith(123);

		const outputChild = fakeProcess();
		let outputSpawned!: () => void;
		const outputDidSpawn = new Promise<void>((resolve) => {
			outputSpawned = resolve;
		});
		const outputTool = createValidationTool(repoRoot, {
			spawnProcess: (() => {
				outputSpawned();
				return outputChild;
			}) as never,
		});
		const output = call(outputTool, { profile: "diff-check" });
		await outputDidSpawn;
		outputChild.stdout.write("x".repeat(70 * 1024));
		outputChild.emit("close", 0);
		const result = await output;
		const textContent = result.content.find((content) => content.type === "text");
		if (!textContent || textContent.type !== "text") throw new Error("Expected text output");
		expect(Buffer.byteLength(textContent.text)).toBeLessThan(65 * 1024);
		expect(JSON.parse(textContent.text)).toMatchObject({ truncated: true });
	});
});
