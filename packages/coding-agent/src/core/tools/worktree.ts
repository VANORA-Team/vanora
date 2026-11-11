import { Type } from "typebox";
import { defineTool } from "../extensions/types.ts";
import { WorktreeManager, type WorktreeSnapshot } from "../worktree-manager.ts";

const parameters = Type.Union([
	Type.Object(
		{
			action: Type.Literal("list"),
			offset: Type.Optional(Type.Integer({ minimum: 0 })),
			limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 20 })),
		},
		{ additionalProperties: false },
	),
	Type.Object({ action: Type.Literal("inspect"), id: Type.String({ minLength: 1 }) }, { additionalProperties: false }),
	Type.Object(
		{
			action: Type.Literal("create"),
			name: Type.String({ minLength: 1, maxLength: 160 }),
			branch: Type.Optional(Type.String({ minLength: 1, maxLength: 255 })),
			baseRef: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
			path: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
		},
		{ additionalProperties: false },
	),
	Type.Object(
		{
			action: Type.Literal("integrate"),
			sourceId: Type.String({ minLength: 1 }),
			targetId: Type.String({ minLength: 1 }),
		},
		{ additionalProperties: false },
	),
	Type.Object({ action: Type.Literal("remove"), id: Type.String({ minLength: 1 }) }, { additionalProperties: false }),
]);

function rejectUnexpectedFields(action: string, params: object, allowedFields: readonly string[]): void {
	const unexpected = Object.keys(params).filter(
		(field) =>
			field !== "action" &&
			!allowedFields.includes(field) &&
			(params as Record<string, unknown>)[field] !== undefined,
	);
	if (unexpected.length > 0) throw new Error(`${action} does not accept field(s): ${unexpected.join(", ")}`);
}

export interface WorktreeIntegrationResult {
	state: "rebased" | "already_integrated" | "conflict";
	sourceId: string;
	targetId: string;
	message: string;
}

interface WorktreeLifecycle {
	list(): Promise<WorktreeSnapshot[]>;
	listCached(): Promise<WorktreeSnapshot[]>;
	refreshStatuses(): Promise<void>;
	inspect(id: string): Promise<WorktreeSnapshot>;
	create(input: { name: string; branch?: string; baseRef?: string; path?: string }): Promise<WorktreeSnapshot>;
	integrate(sourceId: string, targetId: string): Promise<WorktreeIntegrationResult>;
	remove(id: string): Promise<void>;
}

export interface WorktreeControlSurface extends WorktreeLifecycle {
	isInUse(id: string): boolean;
}

export interface WorktreeToolOptions {
	isWorktreeInUse?: (id: string) => boolean | Promise<boolean>;
}

export interface WorktreeControlSurfaceOptions {
	isWorktreeInUse?: (id: string) => boolean;
}

function createWorktreeLifecycle(
	manager: WorktreeManager,
	isWorktreeInUse: WorktreeToolOptions["isWorktreeInUse"],
): WorktreeLifecycle {
	return {
		list: () => manager.list(),
		listCached: () => manager.listCached(),
		refreshStatuses: () => manager.refreshStatuses(),
		inspect: (id) => manager.inspect(id),
		create: (input) => manager.create(input),
		async integrate(sourceId, targetId) {
			for (const id of [sourceId, targetId]) {
				if (await isWorktreeInUse?.(id)) {
					throw new Error(
						`Cannot integrate worktree "${worktreeLabel(manager, id)}" while it is used by an active agent`,
					);
				}
			}
			return manager.integrate(sourceId, targetId);
		},
		async remove(id) {
			if (await isWorktreeInUse?.(id)) {
				throw new Error(`Worktree "${worktreeLabel(manager, id)}" is used by a running agent`);
			}
			await manager.remove(id);
		},
	};
}

/** Human label for errors: the cached name, never the internal id. */
function worktreeLabel(manager: WorktreeManager, id: string): string {
	if (id === "root") return "root";
	return manager.cachedName(id) ?? "unnamed worktree";
}

/** Share lifecycle operations and active-use guards between the tool and the interactive UI. */
export function createWorktreeControlSurface(
	manager: WorktreeManager,
	options: WorktreeControlSurfaceOptions = {},
): WorktreeControlSurface {
	const lifecycle = createWorktreeLifecycle(manager, options.isWorktreeInUse);
	return {
		...lifecycle,
		isInUse: (id) => options.isWorktreeInUse?.(id) ?? false,
	};
}

/** Create model-facing worktree lifecycle operations backed by Git worktrees. */
export function createWorktreeTool(
	manager: WorktreeManager,
	options?: WorktreeToolOptions,
): ReturnType<typeof defineWorktreeTool>;
export function createWorktreeTool(controls: WorktreeControlSurface): ReturnType<typeof defineWorktreeTool>;
export function createWorktreeTool(
	managerOrControls: WorktreeManager | WorktreeControlSurface,
	options: WorktreeToolOptions = {},
) {
	const controls =
		managerOrControls instanceof WorktreeManager
			? createWorktreeLifecycle(managerOrControls, options.isWorktreeInUse)
			: managerOrControls;
	return defineWorktreeTool(controls);
}

function defineWorktreeTool(controls: WorktreeLifecycle) {
	return defineTool<typeof parameters, unknown>({
		name: "worktree",
		label: "Manage worktrees",
		description:
			"Use paginated `list` with optional offset/limit, `inspect` or `remove` with id, `create` with name and optional branch/baseRef/path, or `integrate` with sourceId and targetId. List shows short summaries; inspect returns path and commit details. Create uses a new branch from baseRef (default HEAD) under the configured worktree root; path is relative to that root. Integrate requires clean, idle worktrees and rebases the target onto the source without a merge commit. If conflicts occur, resolve them and run `git rebase --continue` in the target worktree; do not retry while that rebase is active. Remove refuses dirty worktrees, ignored files, or a branch whose commits are merged nowhere else; it deletes the branch it created with the worktree and never stops agents.",
		promptSnippet: "Manage isolated Git worktrees for task assignments and integration.",
		exposure: "model-only",
		parameters,
		async execute(_toolCallId, params) {
			switch (params.action) {
				case "list": {
					rejectUnexpectedFields(params.action, params, ["offset", "limit"]);
					const allWorktrees = await controls.list();
					const offset = params.offset ?? 0;
					const limit = params.limit ?? 10;
					const worktrees = allWorktrees.slice(offset, offset + limit);
					const summaries = worktrees.map((worktree) => ({
						id: worktree.id,
						name: worktree.name,
						branch: worktree.branch,
						primary: worktree.primary,
						dirty: worktree.dirty,
						changedFiles: worktree.changedFiles,
					}));
					const pagination = {
						offset,
						limit,
						total: allWorktrees.length,
						nextOffset: offset + worktrees.length < allWorktrees.length ? offset + worktrees.length : null,
					};
					const text =
						allWorktrees.length === 0
							? "No Git worktrees found."
							: worktrees.length === 0
								? `No worktrees in this page (${allWorktrees.length} total).`
								: `Showing worktrees ${offset + 1}-${offset + worktrees.length} of ${allWorktrees.length}:\n${worktrees
										.map(
											(worktree) =>
												`[${worktree.id}] ${worktree.name} · ${worktree.branch ?? "detached"} · ${worktree.dirty ? `${worktree.changedFiles} changed` : "clean"}`,
										)
										.join("\n")}`;
					return {
						content: [{ type: "text", text }],
						details: { worktrees: summaries, pagination },
					};
				}
				case "inspect": {
					rejectUnexpectedFields(params.action, params, ["id"]);
					if (!params.id) throw new Error("inspect requires id");
					const worktree = await controls.inspect(params.id);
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
					rejectUnexpectedFields(params.action, params, ["name", "branch", "baseRef", "path"]);
					if (!params.name) throw new Error("create requires name");
					const worktree = await controls.create({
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
					rejectUnexpectedFields(params.action, params, ["sourceId", "targetId"]);
					if (!params.sourceId || !params.targetId) throw new Error("integrate requires sourceId and targetId");
					const result = await controls.integrate(params.sourceId, params.targetId);
					return {
						content: [{ type: "text", text: `${result.state}: ${result.message}` }],
						details: result,
						isError: result.state === "conflict",
					};
				}
				case "remove": {
					rejectUnexpectedFields(params.action, params, ["id"]);
					if (!params.id) throw new Error("remove requires id");
					const id = params.id;
					// The removed worktree is gone from every list afterwards, so its name is read first.
					const name = (await controls.listCached()).find((worktree) => worktree.id === id)?.name;
					await controls.remove(id);
					return {
						content: [
							{
								type: "text",
								text: `Removed worktree ${name ? `"${name}"` : id} and the branch it was created with.`,
							},
						],
						details: { id, ...(name ? { name } : {}), removed: true },
					};
				}
			}
		},
	});
}
