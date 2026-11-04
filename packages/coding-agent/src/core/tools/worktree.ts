import { StringEnum } from "@vanora/ai";
import { Type } from "typebox";
import { defineTool } from "../extensions/types.ts";
import type { WorktreeManager } from "../worktree-manager.ts";

const parameters = Type.Object(
	{
		action: StringEnum(["list", "inspect", "create", "integrate", "remove"] as const),
		id: Type.Optional(Type.String()),
		name: Type.Optional(Type.String()),
		branch: Type.Optional(Type.String()),
		baseRef: Type.Optional(Type.String()),
		path: Type.Optional(Type.String()),
		sourceId: Type.Optional(Type.String()),
		targetId: Type.Optional(Type.String()),
	},
	{ additionalProperties: false },
);

export interface WorktreeToolOptions {
	isWorktreeInUse?: (id: string) => boolean | Promise<boolean>;
}

/** Create model-facing worktree lifecycle operations backed by Git worktrees. */
export function createWorktreeTool(manager: WorktreeManager, options: WorktreeToolOptions = {}) {
	return defineTool<typeof parameters, unknown>({
		name: "worktree",
		label: "Manage worktrees",
		description:
			"List, inspect, create, integrate, or remove a Git worktree. Create uses a new branch from `baseRef` (default HEAD) under the configured worktree root; `path` is relative to that root. Integrate requires clean, idle worktrees and rebases the target onto the source without a merge commit. If conflicts occur, resolve them and run `git rebase --continue` in the target integration worktree; do not retry while that rebase is active. Remove refuses dirty or ignored files, keeps the branch, and never stops agents.",
		promptSnippet: "Manage isolated Git worktrees for task assignments and integration.",
		exposure: "model-only",
		parameters,
		async execute(_toolCallId, params) {
			switch (params.action) {
				case "list": {
					const worktrees = await manager.list();
					return {
						content: [
							{
								type: "text",
								text:
									worktrees.length === 0
										? "No Git worktrees found."
										: worktrees
												.map(
													(worktree) =>
														`[${worktree.id}] ${worktree.name} · ${worktree.branch ?? "detached"} · ${worktree.dirty ? `${worktree.changedFiles} changed` : "clean"}`,
												)
												.join("\n"),
							},
						],
						details: { worktrees },
					};
				}
				case "inspect": {
					if (!params.id) throw new Error("inspect requires id");
					const worktree = await manager.inspect(params.id);
					return {
						content: [
							{
								type: "text",
								text: `[${worktree.id}] ${worktree.name}: ${worktree.path} (${worktree.branch ?? "detached"}, ${worktree.dirty ? `${worktree.changedFiles} changed` : "clean"})`,
							},
						],
						details: { worktree },
					};
				}
				case "create": {
					if (!params.name) throw new Error("create requires name");
					const worktree = await manager.create({
						name: params.name,
						...(params.branch ? { branch: params.branch } : {}),
						...(params.baseRef ? { baseRef: params.baseRef } : {}),
						...(params.path ? { path: params.path } : {}),
					});
					return {
						content: [
							{
								type: "text",
								text: `Created [${worktree.id}] ${worktree.name} on ${worktree.branch}: ${worktree.path}`,
							},
						],
						details: { worktree },
					};
				}
				case "integrate": {
					if (!params.sourceId || !params.targetId) throw new Error("integrate requires sourceId and targetId");
					for (const id of [params.sourceId, params.targetId]) {
						if (await options.isWorktreeInUse?.(id)) {
							throw new Error(`Cannot integrate worktree ${id} while it is used by an active agent`);
						}
					}
					const result = await manager.integrate(params.sourceId, params.targetId);
					return {
						content: [{ type: "text", text: `${result.state}: ${result.message}` }],
						details: result,
						isError: result.state === "conflict",
					};
				}
				case "remove": {
					if (!params.id) throw new Error("remove requires id");
					if (await options.isWorktreeInUse?.(params.id)) {
						throw new Error(`Worktree ${params.id} is used by a running agent`);
					}
					await manager.remove(params.id);
					return {
						content: [{ type: "text", text: `Removed worktree ${params.id}; its branch was kept.` }],
						details: { id: params.id, removed: true },
					};
				}
			}
		},
	});
}
