import type { ChildProcess } from "node:child_process";
import { spawn, spawnSync } from "node:child_process";
import { realpath } from "node:fs/promises";
import { isAbsolute, relative, resolve, sep } from "node:path";
import { StringEnum } from "@vanora/ai";
import { Type } from "typebox";
import { killProcessTree } from "../../utils/shell.ts";
import { defineTool } from "../extensions/types.ts";

export const VALIDATION_PROFILES = ["check", "diff-check", "test"] as const;
export type ValidationProfile = (typeof VALIDATION_PROFILES)[number];

const MAX_OUTPUT_BYTES = 64 * 1024;
const MAX_TIMEOUT_MS = 5 * 60 * 1000;
const MAX_CLEANUP_GRACE_MS = 5 * 1000;
const TEST_ROOTS = ["packages/ai/test", "packages/agent/test", "packages/coding-agent/test", "packages/tui/test"];
const SAFE_ENV_NAMES = new Set([
	"PATH",
	"HOME",
	"TMPDIR",
	"TMP",
	"TEMP",
	"LANG",
	"LC_ALL",
	"LC_CTYPE",
	"LC_MESSAGES",
	"TZ",
	"CI",
	"NODE_ENV",
	"NO_COLOR",
	"FORCE_COLOR",
	"TERM",
	"SYSTEMROOT",
	"SystemRoot",
	"WINDIR",
	"COMSPEC",
	"PATHEXT",
	"USERPROFILE",
	"APPDATA",
	"LOCALAPPDATA",
]);

interface ProcessResult {
	output: string;
	truncated: boolean;
	exitCode: number | null;
	termination: "exited" | "signaled" | "timed_out" | "aborted" | "spawn_error" | "termination_failed";
	cleanupStatus: "not_needed" | "tree_kill_requested" | "direct_child_kill_requested" | "child_closed" | "unconfirmed";
	error?: string;
}

export interface ValidationIdentity {
	ownerId: string;
	taskId: string;
	agentId: string;
	attempt: number;
	anchorId?: string;
	navigationGeneration?: number;
}

interface ValidationToolOptions {
	spawnProcess?: typeof spawn;
	killTree?: (pid: number) => undefined | boolean;
	getIdentity?: () => ValidationIdentity;
}

function safeEnvironment(): NodeJS.ProcessEnv {
	return Object.fromEntries(Object.entries(process.env).filter(([name]) => SAFE_ENV_NAMES.has(name)));
}

async function resolveTestFile(
	repoRoot: string,
	file: string,
): Promise<{ path: string; cwd: string; runner: "vitest" | "node" }> {
	if (
		!file ||
		file.includes("\\") ||
		isAbsolute(file) ||
		file.split("/").some((part) => part === ".." || part === ".")
	) {
		throw new Error("testFile must be a normalized repo-relative test path");
	}
	if (!file.endsWith(".test.ts") || !TEST_ROOTS.some((root) => file.startsWith(`${root}/`))) {
		throw new Error("testFile must be one .test.ts file under an approved package test directory");
	}
	const absolute = resolve(repoRoot, file);
	const relativePath = relative(repoRoot, absolute);
	if (relativePath.startsWith(`..${sep}`) || isAbsolute(relativePath))
		throw new Error("testFile is outside the repository");
	const actualPath = await realpath(absolute);
	if (actualPath !== absolute) throw new Error("testFile may not resolve through a symlink");
	const runner = file.startsWith("packages/tui/test/") ? "node" : "vitest";
	const packagePath = file.split("/").slice(0, 2).join("/");
	return { path: absolute, cwd: resolve(repoRoot, packagePath), runner };
}

function approvedCommand(
	root: string,
	profile: ValidationProfile,
	file?: string,
): { executable: string; args: string[]; cwd: string } | Promise<{ executable: string; args: string[]; cwd: string }> {
	if (!VALIDATION_PROFILES.includes(profile)) throw new Error("Unknown validation profile");
	if (profile === "check") return { executable: "npm", args: ["run", "check:readonly"], cwd: root };
	if (profile === "diff-check") return { executable: "git", args: ["diff", "--check"], cwd: root };
	if (!file) throw new Error("test profile requires testFile");
	return resolveTestFile(root, file).then(({ path, cwd, runner }) =>
		runner === "node"
			? { executable: process.execPath, args: ["--test", path], cwd }
			: {
					executable: process.execPath,
					args: [resolve(root, "node_modules/vitest/dist/cli.js"), "--run", path],
					cwd,
				},
	);
}

async function runProcess(
	command: { executable: string; args: string[]; cwd: string },
	signal: AbortSignal | undefined,
	options: ValidationToolOptions,
): Promise<ProcessResult> {
	if (signal?.aborted)
		return { output: "", truncated: false, exitCode: null, termination: "aborted", cleanupStatus: "not_needed" };
	const spawnProcess = options.spawnProcess ?? spawn;
	let child: ChildProcess;
	try {
		child = spawnProcess(command.executable, command.args, {
			cwd: command.cwd,
			env: safeEnvironment(),
			shell: false,
			detached: process.platform !== "win32",
			windowsHide: true,
			stdio: ["ignore", "pipe", "pipe"],
		}) as ChildProcess;
	} catch (error) {
		return {
			output: "",
			truncated: false,
			exitCode: null,
			termination: "spawn_error",
			cleanupStatus: "not_needed",
			error: error instanceof Error ? error.message : String(error),
		};
	}
	const chunks: Buffer[] = [];
	let outputBytes = 0;
	let truncated = false;
	const collect = (chunk: Buffer | string) => {
		const data = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk);
		const available = MAX_OUTPUT_BYTES - outputBytes;
		if (available > 0) {
			const kept = data.subarray(0, available);
			chunks.push(kept);
			outputBytes += kept.length;
		}
		if (data.length > available) truncated = true;
	};
	child.stdout?.on("data", collect);
	child.stderr?.on("data", collect);

	return new Promise((resolveResult) => {
		let settled = false;
		let termination: ProcessResult["termination"] | undefined;
		let cleanupStatus: ProcessResult["cleanupStatus"] = "not_needed";
		let terminationError: string | undefined;
		let timeout: ReturnType<typeof setTimeout> | undefined;
		let cleanupTimeout: ReturnType<typeof setTimeout> | undefined;
		let cleanupFallbackAttempted = false;
		let onError: ((error: Error) => void) | undefined;
		let onClose: ((code: number | null, signal: NodeJS.Signals | null) => void) | undefined;
		const appendTerminationError = (error: string) => {
			terminationError = [terminationError, error].filter(Boolean).join("; ");
		};
		const finish = (code: number | null, error?: string) => {
			if (settled) return;
			settled = true;
			if (timeout) clearTimeout(timeout);
			if (cleanupTimeout) clearTimeout(cleanupTimeout);
			signal?.removeEventListener("abort", abort);
			if (onError) child.removeListener("error", onError);
			if (onClose) child.removeListener("close", onClose);
			child.stdout?.removeListener("data", collect);
			child.stderr?.removeListener("data", collect);
			if (termination && termination !== "termination_failed" && cleanupStatus !== "unconfirmed")
				cleanupStatus = "child_closed";
			resolveResult({
				output: Buffer.concat(chunks).toString("utf8"),
				truncated,
				exitCode: termination === undefined ? code : null,
				termination: termination ?? (code === null ? "signaled" : "exited"),
				cleanupStatus,
				...((error ?? terminationError) ? { error: error ?? terminationError } : {}),
			});
		};
		const cleanupGraceExpired = () => {
			if (settled) return;
			if (!cleanupFallbackAttempted) {
				cleanupFallbackAttempted = true;
				try {
					if (child.kill("SIGKILL") === false) throw new Error("Direct child kill was not accepted");
					cleanupStatus = "direct_child_kill_requested";
				} catch (error) {
					appendTerminationError(error instanceof Error ? error.message : String(error));
				}
			}
			if (settled) return;
			cleanupStatus = "unconfirmed";
			appendTerminationError(`Subprocess did not close within the ${MAX_CLEANUP_GRACE_MS}ms cleanup grace`);
			finish(null);
		};
		const armCleanupGrace = () => {
			if (!cleanupTimeout && !settled) cleanupTimeout = setTimeout(cleanupGraceExpired, MAX_CLEANUP_GRACE_MS);
		};
		const requestDirectChildKill = () => {
			cleanupFallbackAttempted = true;
			try {
				if (child.kill("SIGKILL") === false) throw new Error("Direct child kill was not accepted");
				cleanupStatus = "direct_child_kill_requested";
				armCleanupGrace();
			} catch (error) {
				termination = "termination_failed";
				cleanupStatus = "unconfirmed";
				appendTerminationError(error instanceof Error ? error.message : String(error));
				finish(null);
			}
		};
		const kill = (reason: "timed_out" | "aborted") => {
			if (termination || settled) return;
			termination = reason;
			try {
				if (child.pid) {
					if ((options.killTree ?? killProcessTree)(child.pid) === false)
						throw new Error("Process-tree kill was not accepted");
					cleanupStatus = "tree_kill_requested";
					armCleanupGrace();
					return;
				}
			} catch (error) {
				appendTerminationError(error instanceof Error ? error.message : String(error));
			}
			requestDirectChildKill();
		};
		const abort = () => kill("aborted");
		timeout = setTimeout(() => kill("timed_out"), MAX_TIMEOUT_MS);
		onError = (error) => {
			if (termination) {
				termination = "termination_failed";
				cleanupStatus = "unconfirmed";
				appendTerminationError(error.message);
				finish(null);
				return;
			}
			termination = "spawn_error";
			finish(null, error.message);
		};
		onClose = (code) => finish(code);
		child.once("error", onError);
		child.once("close", onClose);
		if (signal) signal.addEventListener("abort", abort, { once: true });
		if (signal?.aborted) abort();
	});
}

const parameters = Type.Object(
	{
		profile: StringEnum(VALIDATION_PROFILES),
		testFile: Type.Optional(Type.String()),
	},
	{ additionalProperties: false },
);

/** Create a model-only tool exposing fixed validation profiles, not a general command runner. */
export function createValidationTool(repoPath: string, options: ValidationToolOptions = {}) {
	return defineTool<typeof parameters, unknown>({
		name: "validation",
		label: "Run validation",
		description:
			"Run one approved repository validation profile: `check` (npm run check:readonly, which runs the repository check chain without Biome auto-writing), `diff-check` (git diff --check), or `test` (one .test.ts file under an approved package test directory). This is a command allowlist, not an OS sandbox: approved test files and project scripts execute repository code with this process's permissions and may have side effects. Only a small explicit environment allowlist is inherited; this does not guarantee isolation. Output is capped at 64 KiB and each run has a hard five-minute timeout.",
		promptSnippet:
			"Run an allowlisted repository validation profile; project code may have side effects and this is not an OS sandbox.",
		exposure: "model-only",
		parameters,
		async execute(toolCallId, params, signal) {
			const startedAt = new Date().toISOString();
			const identity = options.getIdentity?.();
			const requestedRoot = await realpath(repoPath);
			const rootResult = spawnSync("git", ["-C", requestedRoot, "rev-parse", "--show-toplevel"], {
				encoding: "utf8",
				shell: false,
				env: safeEnvironment(),
			});
			if (rootResult.status !== 0 || !rootResult.stdout.trim()) {
				throw new Error("Could not resolve the validation repository root");
			}
			const root = await realpath(rootResult.stdout.trim());
			const command = await approvedCommand(root, params.profile, params.testFile);
			if (params.profile !== "test" && params.testFile !== undefined) {
				throw new Error(`${params.profile} does not accept testFile`);
			}
			if (params.profile === "test" && params.testFile === undefined) {
				throw new Error("test profile requires testFile");
			}
			const result = await runProcess(command, signal, options);
			const facts = {
				executionId: toolCallId,
				...(identity ?? {}),
				profile: params.profile,
				cwd: command.cwd,
				argv: [command.executable, ...command.args],
				startedAt,
				finishedAt: new Date().toISOString(),
				termination: result.termination,
				cleanupStatus: result.cleanupStatus,
				exitCode: result.exitCode,
				truncated: result.truncated,
				...(result.error ? { error: result.error } : {}),
			};
			const details = { ...facts, output: result.output };
			return {
				content: [{ type: "text", text: JSON.stringify(details) }],
				details,
				isError: result.termination !== "exited" || result.exitCode !== 0,
			};
		},
	});
}
