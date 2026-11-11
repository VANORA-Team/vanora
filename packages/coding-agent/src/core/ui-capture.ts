/**
 * UI expectations: the project's capture declaration, the scratch directory drafts live in, the
 * golden normalization renders are compared under, and the side-by-side view of a confirmed
 * draft and an actual render.
 */
import { spawn } from "node:child_process";
import { appendFile, mkdir, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { dirname, join, relative, resolve } from "node:path";
import { truncateToWidth, visibleWidth } from "@vanora/tui";
import { stripAnsi } from "../utils/ansi.ts";
import type { OrchestrationCapture } from "./settings-schema.ts";

export type CaptureMode = OrchestrationCapture["mode"];
export type CaptureSource = OrchestrationCapture["source"];

export const CAPTURE_MODES: readonly CaptureMode[] = ["tui", "webui", "screenshot", "text", "none"];

/** What the harness proposes before the user confirms a declaration. */
export interface CaptureSuggestion {
	mode: CaptureMode;
	source: Exclude<CaptureSource, "user">;
	/** Why this mode, in the user's language. */
	reason: string;
}

/** The answer that gates a capture declaration in the pending window. */
export const CAPTURE_BLOCKS = "界面确认";

const CAPTURE_EFFECT: Readonly<Record<CaptureMode, string>> = {
	tui: "终端界面：渲染为终端文本后对照",
	webui: "网页界面：在浏览器里渲染后对照",
	screenshot: "截图对照",
	text: "纯文本输出对照",
	none: "无法采集：交付时给出带文件行号的事实、未核实清单、建议与依据",
};

/** An explicit `capture: <mode>` (or `界面采集：<mode>`) line in AGENTS.md. */
const AGENTS_DECLARATION =
	/^[\s>*-]*(?:\*\*)?(?:vanora[\s_-]*)?(?:ui[\s_-]*)?(?:capture|界面采集)(?:\*\*)?\s*[:：=]\s*`?(tui|webui|screenshot|text|none)\b/im;

/** The capture mode AGENTS.md declares explicitly, if any. */
export function declaredCapture(agentsMd: string): CaptureMode | undefined {
	const match = AGENTS_DECLARATION.exec(agentsMd);
	return match ? (match[1]!.toLowerCase() as CaptureMode) : undefined;
}

const WEB_PACKAGES = [
	"react",
	"react-dom",
	"vue",
	"svelte",
	"@sveltejs/kit",
	"vite",
	"next",
	"nuxt",
	"@angular/core",
	"solid-js",
	"preact",
	"astro",
];
const TUI_PACKAGES = ["ink", "blessed", "neo-blessed", "terminal-kit", "@opentui/core"];
/** Package names like `@scope/tui`, `my-tui` or `tui-kit` name a terminal UI library. */
const TUI_NAME = /(?:^|[/-])tui(?:$|[/-])/;

interface PackageManifest {
	name?: unknown;
	dependencies?: unknown;
	devDependencies?: unknown;
	peerDependencies?: unknown;
	workspaces?: unknown;
}

function manifestNames(manifest: PackageManifest): string[] {
	const names: string[] = typeof manifest.name === "string" ? [manifest.name] : [];
	for (const field of [manifest.dependencies, manifest.devDependencies, manifest.peerDependencies]) {
		if (field && typeof field === "object") names.push(...Object.keys(field));
	}
	return names;
}

/** Infer the capture mode from package manifests: a TUI library → tui, a web framework → webui, else text. */
export function inferCapture(manifests: readonly PackageManifest[]): { mode: CaptureMode; reason: string } {
	const names = manifests.flatMap(manifestNames);
	const tui = names.find((name) => TUI_PACKAGES.includes(name) || TUI_NAME.test(name));
	if (tui) return { mode: "tui", reason: `依赖或包名 ${tui} 是终端界面库` };
	const web = names.find((name) => WEB_PACKAGES.includes(name));
	if (web) return { mode: "webui", reason: `依赖 ${web} 是网页前端框架` };
	return { mode: "text", reason: "没有发现终端界面库或网页前端框架" };
}

async function readText(path: string): Promise<string | undefined> {
	try {
		return await readFile(path, "utf8");
	} catch {
		return undefined;
	}
}

async function readManifest(path: string): Promise<PackageManifest | undefined> {
	const text = await readText(path);
	if (text === undefined) return undefined;
	try {
		const parsed: unknown = JSON.parse(text);
		return parsed && typeof parsed === "object" ? (parsed as PackageManifest) : undefined;
	} catch {
		return undefined;
	}
}

/** The root manifest plus every workspace package one level under a `dir/*` workspace pattern. */
async function projectManifests(repoRoot: string): Promise<PackageManifest[]> {
	const root = await readManifest(join(repoRoot, "package.json"));
	if (!root) return [];
	const manifests = [root];
	const workspaces = root.workspaces;
	const patterns = Array.isArray(workspaces)
		? workspaces
		: workspaces && typeof workspaces === "object" && "packages" in workspaces
			? workspaces.packages
			: [];
	for (const pattern of Array.isArray(patterns) ? patterns : []) {
		if (typeof pattern !== "string" || !pattern.endsWith("/*")) continue;
		const dir = join(repoRoot, pattern.slice(0, -2));
		let entries: string[];
		try {
			entries = await readdir(dir);
		} catch {
			continue;
		}
		for (const entry of entries.sort()) {
			const manifest = await readManifest(join(dir, entry, "package.json"));
			if (manifest) manifests.push(manifest);
		}
	}
	return manifests;
}

/** AGENTS.md's explicit declaration, else the mode the project type suggests. */
export async function suggestCapture(repoRoot: string): Promise<CaptureSuggestion> {
	const agentsMd = await readText(join(repoRoot, "AGENTS.md"));
	const declared = agentsMd === undefined ? undefined : declaredCapture(agentsMd);
	if (declared) return { mode: declared, source: "agents-md", reason: "仓库 AGENTS.md 明确声明" };
	const inferred = inferCapture(await projectManifests(repoRoot));
	return { mode: inferred.mode, source: "inferred", reason: inferred.reason };
}

/** The pending question that asks the user to confirm the project's capture declaration. */
export function captureQuestion(suggestion: CaptureSuggestion): {
	question: string;
	options: { id: string; label: string; effect: string }[];
} {
	const others = CAPTURE_MODES.filter((mode) => mode !== suggestion.mode);
	return {
		question: `本项目的界面预期怎样采集来对照？建议：${suggestion.mode}（${suggestion.reason}）。确认后写入项目配置，本仓库之后的任务都按它采集。\n背景：任务预期里有界面草稿，开工前需要定下采集方式。`,
		options: [
			// The suggested option's id carries where the suggestion came from.
			{ id: suggestion.source, label: suggestion.mode, effect: `${CAPTURE_EFFECT[suggestion.mode]}（建议）` },
			...others.map((mode) => ({ id: "user", label: mode, effect: CAPTURE_EFFECT[mode] })),
		],
	};
}

/**
 * The declaration an answer to `captureQuestion` confirms: an option label, a confirmation of the
 * suggestion (the first option), or a mode named in the answer. Undefined when it names none.
 */
export function captureFromAnswer(
	answer: string,
	options: readonly { id: string; label: string }[],
	confirmations: ReadonlySet<string>,
): { mode: CaptureMode; source: CaptureSource } | undefined {
	const trimmed = answer.trim().toLowerCase();
	const suggested = options[0];
	const fromOption = (option: { id: string; label: string } | undefined) => {
		if (!option || !CAPTURE_MODES.includes(option.label as CaptureMode)) return undefined;
		const source: CaptureSource = option.id === "agents-md" || option.id === "inferred" ? option.id : "user";
		return { mode: option.label as CaptureMode, source };
	};
	if (confirmations.has(trimmed)) return fromOption(suggested);
	const exact = options.find((option) => option.label.toLowerCase() === trimmed);
	if (exact) return fromOption(exact);
	const named = CAPTURE_MODES.find((mode) => new RegExp(`\\b${mode}\\b`).test(trimmed));
	if (!named) return undefined;
	return fromOption(options.find((option) => option.label === named)) ?? { mode: named, source: "user" };
}

/** Run git and collect its exit code and stdout; a git that cannot start reports code -1. */
function runGit(cwd: string, args: readonly string[]): Promise<{ code: number; stdout: string }> {
	const { promise, resolve: settle } = Promise.withResolvers<{ code: number; stdout: string }>();
	const child = spawn("git", args, { cwd, shell: false, windowsHide: true, stdio: ["ignore", "pipe", "ignore"] });
	let stdout = "";
	child.stdout?.on("data", (chunk: Buffer | string) => {
		stdout += chunk.toString();
	});
	child.once("error", () => settle({ code: -1, stdout }));
	child.once("close", (code) => settle({ code: code ?? -1, stdout }));
	return promise;
}

/** The repository root holding `cwd`, or `cwd` itself outside Git. */
export async function findRepoRoot(cwd: string): Promise<string> {
	const top = await runGit(cwd, ["rev-parse", "--show-toplevel"]);
	return top.code === 0 && top.stdout.trim() ? top.stdout.trim() : cwd;
}

/**
 * Keep a harness-written file at `path` (relative to the repository root, `/`-separated) out of
 * Git, so writing it never leaves the root worktree dirty: an untracked file is added to the
 * repository's `info/exclude`, which lives outside every worktree. A file Git already tracks cannot
 * be ignored, so writing it would dirty the checkout: that throws. Outside Git nothing happens.
 */
export async function excludeFromGit(repoRoot: string, path: string): Promise<void> {
	const exclude = await runGit(repoRoot, ["rev-parse", "--git-path", "info/exclude"]);
	if (exclude.code !== 0 || !exclude.stdout.trim()) return;
	if ((await runGit(repoRoot, ["ls-files", "--error-unmatch", "--", path])).code === 0)
		throw new Error(`${path} is tracked by Git; writing it would leave the root worktree with uncommitted changes`);
	if ((await runGit(repoRoot, ["check-ignore", "-q", "--no-index", "--", path])).code === 0) return;
	const file = resolve(repoRoot, exclude.stdout.trim());
	await mkdir(dirname(file), { recursive: true });
	const existing = await readFile(file, "utf8").catch(() => "");
	await appendFile(file, `${existing && !existing.endsWith("\n") ? "\n" : ""}/${path}\n`);
}

/** `<repo>/.vanora/scratch`: drafts of every session, ignored by Git through its own `.gitignore`. */
export function scratchRoot(repoRoot: string): string {
	return join(repoRoot, ".vanora", "scratch");
}

/** The session's (or one task's) scratch directory, created on first use. */
export async function ensureScratchDir(repoRoot: string, sessionId: string, taskId?: string): Promise<string> {
	const root = scratchRoot(repoRoot);
	const dir = taskId ? join(root, sessionId, taskId) : join(root, sessionId);
	await mkdir(dir, { recursive: true });
	// Ignore everything under scratch, including this file, whatever the repository's own .gitignore says.
	await writeFile(join(root, ".gitignore"), "*\n", { flag: "w" });
	return dir;
}

/** Remove the session's scratch directory, or one task's drafts inside it. */
export async function removeScratch(repoRoot: string, sessionId: string, taskId?: string): Promise<void> {
	const root = scratchRoot(repoRoot);
	await rm(taskId ? join(root, sessionId, taskId) : join(root, sessionId), { recursive: true, force: true });
}

/**
 * Write one visual's draft into the task's scratch directory and return its repository-relative
 * path. An HTML wireframe keeps `.html` so it opens in a browser.
 */
export async function writeVisualDraft(input: {
	repoRoot: string;
	sessionId: string;
	taskId: string;
	index: number;
	form: string;
	draft: string;
}): Promise<string> {
	const dir = await ensureScratchDir(input.repoRoot, input.sessionId, input.taskId);
	const html = /^\s*<(?:!doctype|html|body|div|main|section|form|table|svg)\b/i.test(input.draft);
	const path = join(dir, `visual-${input.index + 1}.${html ? "html" : "txt"}`);
	await writeFile(path, input.draft);
	return relative(input.repoRoot, path);
}

/** Golden normalization: strip ANSI, trim trailing whitespace per line, collapse runs of spaces. */
export function normalizeGolden(text: string): string {
	return stripAnsi(text)
		.replace(/\r\n?/g, "\n")
		.split("\n")
		.map((line) => line.replace(/[ \t]+$/, "").replace(/ {2,}/g, " "))
		.join("\n");
}

function padToWidth(text: string, width: number): string {
	const clipped = truncateToWidth(text, width, "…");
	return clipped + " ".repeat(Math.max(0, width - visibleWidth(clipped)));
}

/**
 * A confirmed draft and an actual render as two text columns; nothing is compared or judged.
 * Both sides are normalized first so terminal colors do not break the columns.
 */
export function sideBySide(draft: string, render: string, columnWidth = 48): string {
	const left = normalizeGolden(draft).split("\n");
	const right = normalizeGolden(render).split("\n");
	const width = Math.max(
		8,
		Math.min(columnWidth, Math.max(visibleWidth("确认稿"), ...left.map((line) => visibleWidth(line)))),
	);
	const rows = [`${padToWidth("确认稿", width)} │ 实际渲染`, `${"─".repeat(width)}─┼─${"─".repeat(width)}`];
	for (let index = 0; index < Math.max(left.length, right.length); index++) {
		rows.push(`${padToWidth(left[index] ?? "", width)} │ ${truncateToWidth(right[index] ?? "", columnWidth, "…")}`);
	}
	return rows.join("\n");
}
