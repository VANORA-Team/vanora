/** Commands a read-only subtask may run: no shell, an allowlist of irreversible refusals, and a worktree guard. */
import { spawnSync } from "node:child_process";

/** Subcommands refused even for a read-only role; `fetch` stays allowed because the worktree cannot change. */
const DENIED: readonly (readonly string[])[] = [
	["git", "push"],
	["git", "reset"],
	["git", "clean"],
	["git", "apply"],
	["git", "commit"],
	["git", "checkout"],
	["git", "switch"],
	["git", "merge"],
	["git", "rebase"],
	["git", "stash"],
];

/** Why this argv is refused, or undefined when it may run. */
export function deniedReason(argv: readonly string[]): string | undefined {
	const [executable, subcommand] = argv;
	if (!executable) return "An empty command cannot run";
	if (executable !== "git") return undefined;
	const denied = DENIED.find(([tool, verb]) => tool === executable && verb === subcommand);
	return denied ? `git ${subcommand} changes the repository and is refused for a read-only subtask` : undefined;
}

/** Files reported by `git status --porcelain -z`. */
export function parseStatusFiles(output: string): string[] {
	return output
		.split("\0")
		.map((entry) => entry.slice(3).trim())
		.filter(Boolean);
}

/** The worktree's dirty files, used to detect a command that wrote outside its lease. */
export function changedFiles(cwd: string): string[] {
	const result = spawnSync("git", ["status", "--porcelain", "-z"], { cwd, encoding: "utf8" });
	if (result.status !== 0) return [];
	return parseStatusFiles(result.stdout);
}

/** Restore the given files, leaving everything else in the worktree untouched. */
export function revertFiles(cwd: string, files: readonly string[]): void {
	if (files.length === 0) return;
	spawnSync("git", ["checkout", "--", ...files], { cwd });
}
