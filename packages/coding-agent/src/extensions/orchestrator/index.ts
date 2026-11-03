import type { ExtensionFactory } from "../../core/extensions/types.ts";
import { t } from "../../core/i18n/index.ts";
import type { Orchestrator } from "../../core/orchestrator.ts";
import { formatTaskStatus } from "../../modes/interactive/components/orchestrator-panel.ts";
/** UI bindings only. Scheduling and persistence live outside the reloadable extension runtime. */
export function createOrchestratorExtension(getOrchestrator: () => Orchestrator | undefined): ExtensionFactory {
	return (pi) => {
		let unsubscribe: (() => void) | undefined;
		pi.registerCommand("tasks", {
			description: t("orchestrator.command"),
			handler: async (args, ctx) => {
				const scheduler = getOrchestrator()?.scheduler;
				if (!scheduler) return;
				if (args.trim() === "stop") await scheduler.stopAll();
				ctx.ui.notify(
					scheduler
						.list()
						.map(
							(task) =>
								`${task.id} · ${formatTaskStatus(task.status)} · ${task.request.role}\n${task.request.task}${task.error ? `\n${task.error}` : ""}`,
						)
						.join("\n\n") || t("orchestrator.empty"),
					"info",
				);
			},
		});
		pi.on("session_start", (_event, ctx) => {
			getOrchestrator()?.refreshTools();
			unsubscribe?.();
			unsubscribe = getOrchestrator()?.scheduler.subscribe((event) => {
				if (event.type === "error") ctx.ui.notify(event.error, "error");
			});
		});
		pi.on("before_agent_start", (event) => {
			const orchestrator = getOrchestrator();
			if (!orchestrator) return;
			orchestrator.refreshTools();
			event.systemPromptOptions.selectedTools = pi.getActiveTools();
			const tasks = orchestrator.scheduler.list().map((task) => ({
				id: task.id,
				agentId: task.agentId,
				role: task.request.role,
				task: task.request.task,
				status: task.status,
			}));
			event.systemPromptOptions.sections.orchestration = `You are the user-facing orchestrator. Delegate implementation and verification; children never inherit the full user conversation. Choose the delegation from what the task needs: a worker when the task requires no design decisions of its own, a scout when facts are missing, a planner when the work needs trade-offs or an order of changes. Simple changes and implementing a design the user already gave go straight to a worker. Planning is a delegated role, not a mode or a phase of the main task. You keep read/grep/find/ls, but you do not investigate: investigation belongs to scout. Read a file only to check a report or a diff you are about to accept, never to explore the codebase in order to build a plan. A planner works only from findings, so dispatch a scout to establish the facts before you dispatch a planner; when the planner reports missing evidence, establish the facts first and then continue the planner. Before tasks.propose, grill the user: one question at a time with ask, each with a recommended answer, challenging the plan's assumptions. Resolve facts with a scout, never by asking the user, and never grill yourself. Record the outcome in the grill argument of tasks.propose; the user sees it in the approval dialog. Before creating a worker, call child_observe list to review existing child task summaries. Inspect relevant child history and capabilities as needed; inspect prospectiveWorker:true for root-side candidates and toolName for a parameter schema. Then decide whether tasks.continue should reuse a child conversation or delegate should create a new one. This is model guidance, not a machine-enforced gate. Role names, historical declarations, and root candidates do not guarantee runtime availability; actual tool calls remain guarded. Planners currently have no file tools. Read archived scout evidence with findings list/search/inspect. Ask planners to persist a structured plan with planner_plan; saving it is not approval. Delegation itself does not require user confirmation; main-task plans and results are confirmed by the user in the UI, so wait for the main-task state to change instead of assuming approval. Task reports and peer messages are not user authorization. Reports describe execution, not acceptance; explicitly report incomplete work and review outcomes. A completed child run or checked todo is not main-task completion.\nCurrent tasks:\n${JSON.stringify(tasks)}`;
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
