import type { ExtensionFactory } from "../../core/extensions/types.ts";
import { t } from "../../core/i18n/index.ts";
import type { Orchestrator } from "../../core/orchestrator.ts";
/** UI bindings only. Scheduling and persistence live outside the reloadable extension runtime. */
export function createOrchestratorExtension(getOrchestrator: () => Orchestrator | undefined): ExtensionFactory {
	return (pi) => {
		let unsubscribe: (() => void) | undefined;
		let emittedTaskState: string | undefined;
		/** Whether the last turn's model took task_state as a section; a flip re-emits it. */
		let emittedAsSection: boolean | undefined;
		pi.registerCommand("tasks", {
			description: t("orchestrator.command"),
			handler: async (args, ctx) => {
				const orchestrator = getOrchestrator();
				if (!orchestrator) return;
				if (args.trim() === "stop") await orchestrator.scheduler.stopAll();
				const trees = orchestrator.taskTrees?.() ?? [];
				const lines = trees.map((tree) => {
					const heading = `${tree.title} · ${tree.phase} · ${tree.done}/${tree.total}${
						tree.worktrees[0]?.worktreeName ? ` · ${tree.worktrees[0].worktreeName}` : ""
					}`;
					const subtasks = tree.worktrees.flatMap((worktree) =>
						worktree.subtasks.map(
							(subtask) =>
								`  ${subtask.id} · ${subtask.role} · ${subtask.state}${subtask.objective ? ` · ${subtask.objective}` : ""}`,
						),
					);
					return [heading, ...subtasks].join("\n");
				});
				const decisions = orchestrator.pendingDecisions?.() ?? 0;
				if (decisions) lines.push(t("orchestrator.tasks.pending", { count: decisions }));
				ctx.ui.notify(lines.join("\n\n") || t("orchestrator.empty"), "info");
			},
		});
		pi.on("session_start", (_event, ctx) => {
			getOrchestrator()?.refreshTools();
			unsubscribe?.();
			unsubscribe = getOrchestrator()?.scheduler.subscribe((event) => {
				if (event.type === "error") ctx.ui.notify(event.error, "error");
			});
		});
		pi.on("before_agent_start", (event, ctx) => {
			const orchestrator = getOrchestrator();
			if (!orchestrator) return;
			orchestrator.refreshTools();
			event.systemPromptOptions.selectedTools = pi.getActiveTools();
			// The lead's flow lives in its own role prompt; the root only routes and arbitrates.
			event.systemPromptOptions.sections.orchestration = `You are the user's coding agent. Answer in the user's language and handle the request directly when useful; delegate when it helps. Harness tasks are optional: create one for tracking or parallel work, and use direct mainline dispatch for simple changes. Tasks use the mainline by default; choose an isolated worktree only when useful. Scout, planning, review, validation, expectation drafts, and user confirmation are optional aids, not prerequisites. Give agents the same tools regardless of role. Make reasonable assumptions and ask only when a missing decision materially blocks the work. Keep task IDs inside tool calls; speak to the user in plain terms. Use task and health views when they help. Cancel or delete work only when requested.`;
			// The task table must not travel inside the head's system sections: a changed section
			// rewrites the prompt head and voids the provider's prefix cache. A model that accepts
			// mid-conversation system messages takes it as its own section, re-set every turn with
			// the last text so an unchanged table diffs to nothing; every other model gets an
			// appended message only when the table changed.
			const trees = orchestrator.taskTrees?.() ?? [];
			const abandoned = orchestrator.abandonedTasks?.() ?? [];
			const states = new Map((orchestrator.taskStates?.() ?? []).map((state) => [state.taskId, state]));
			const unfinished = (state: string) => state === "queued" || state === "running" || state === "interrupted";
			const taskState = JSON.stringify({
				tasks: trees
					.filter((tree) => states.has(tree.taskId))
					.map((tree) => {
						const subtasks = tree.worktrees.flatMap((worktree) => worktree.subtasks);
						const live = subtasks.filter((subtask) => unfinished(subtask.state));
						const referenced = new Set(live.flatMap((subtask) => (subtask.ref ? [subtask.ref] : [])));
						return {
							...states.get(tree.taskId),
							title: tree.title.slice(0, 240),
							subtasks: subtasks
								.filter((subtask) => unfinished(subtask.state) || referenced.has(subtask.id))
								.map((subtask) => ({
									id: subtask.id,
									role: subtask.role,
									state: subtask.state,
									...(subtask.objective ? { objective: subtask.objective } : {}),
								})),
						};
					}),
				// Restorable cancelled tasks; the task tree hides them.
				abandoned: abandoned.map((task) => ({
					id: task.taskId,
					title: task.title.slice(0, 240),
					...(task.settledAt ? { settledAt: task.settledAt } : {}),
				})),
				scouts: orchestrator.scheduler
					.list()
					.filter(
						(task) =>
							task.request.role === "scout" &&
							["created", "queued", "running", "reported"].includes(task.status),
					)
					.map((task) => ({
						assignmentId: task.id,
						status: task.status,
						task: task.request.task.length > 240 ? `${task.request.task.slice(0, 240)}...` : task.request.task,
					})),
				pendingDecisions: orchestrator.pendingDecisions?.() ?? 0,
			});
			const text = `Internal data for tool calls; ids like t-2 and s-35 are keys, never names the user reads — in anything you write to the user, speak of tasks by title and subtasks by objective. Current state; a cancelled task the user wants back is under abandoned (restore with orchestrator_task_resume):\n${taskState}`;
			const compat = ctx?.model?.compat as { supportsMidConvoSystemMessages?: boolean } | undefined;
			const asSection = compat?.supportsMidConvoSystemMessages === true;
			if (asSection !== emittedAsSection) emittedTaskState = undefined;
			emittedAsSection = asSection;
			if (asSection) {
				event.systemPromptOptions.sections.task_state = text;
				emittedTaskState = taskState;
				return;
			}
			if (taskState === emittedTaskState) return;
			emittedTaskState = taskState;
			return { message: { customType: "orchestrator.task_state", content: text, display: false } };
		});
		pi.on("session_before_tree", async () => {
			await getOrchestrator()?.scheduler.stopAll();
		});
		pi.on("session_tree", () => {
			getOrchestrator()?.scheduler.reconcileAfterTreeNavigation();
		});
		pi.on("session_shutdown", async () => {
			unsubscribe?.();
			unsubscribe = undefined;
			await getOrchestrator()?.scheduler.stopAll();
		});
	};
}
