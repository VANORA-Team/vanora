import { Type } from "typebox";
import { Value } from "typebox/value";
import type { AgentSession } from "./agent-session.ts";
import { createToolNameMatcher } from "./mcp-servers.ts";
import { type CreateSessionHostOptions, createSessionHost } from "./session-host-sdk.ts";
import { applyToolModifiers, isToolModifier } from "./settings-manager.ts";
import { childRoleTools, isOrchestratorTool, TaskScheduler, type TaskSchedulerOptions } from "./task-scheduler.ts";
import { createAgentMessageTool, createDelegateTool, createTasksTool } from "./tools/delegate.ts";

const WORKER_TOOLS_ENTRY = "vanora.orchestrator.worker-tools";
const WorkerToolsSchema = Type.Object({ tools: Type.Array(Type.String()) });

/**
 * Whether the root tool selection leaves the `delegate` tool enabled. Interactive mode uses this
 * before loading the orchestration bindings; a filtered-out delegate means a normal agent session.
 */
export function isOrchestrationEnabled(options: {
	tools?: string[];
	excludeTools?: string[];
	noTools?: "all" | "builtin";
}): boolean {
	if (options.excludeTools && createToolNameMatcher(options.excludeTools)("delegate")) return false;
	const modifiers = options.tools?.some(isToolModifier) ? options.tools : undefined;
	if (modifiers) {
		return options.noTools !== "all" || applyToolModifiers([], modifiers).includes("delegate");
	}
	if (options.tools === undefined) return options.noTools !== "all";
	return createToolNameMatcher(options.tools)("delegate");
}

export interface OrchestratorOptions {
	session: AgentSession;
	agentDir?: string;
	childResources?: CreateSessionHostOptions["childResources"];
	createChildSession?: CreateSessionHostOptions["createChildSession"];
	limits?: Pick<TaskSchedulerOptions, "maxConcurrent" | "maxAgents" | "maxDispatches" | "maxMessages">;
}

export interface Orchestrator {
	scheduler: TaskScheduler;
	/** Capture newly registered worker tools, then keep the root on its orchestration loadout. */
	refreshTools(): void;
	dispose(): Promise<void>;
}

/** Adopt an existing conversation without sharing its history or extension runtime with children. */
export async function createOrchestrator(options: OrchestratorOptions): Promise<Orchestrator> {
	const root = options.session;
	if (!root.isToolAllowed("delegate")) {
		throw new Error(
			"createOrchestrator requires the delegate tool; --tools, --exclude-tools, or --no-tools filtered it out",
		);
	}
	const savedTools = root.sessionManager
		.getBranch()
		.findLast((entry) => entry.type === "custom" && entry.customType === WORKER_TOOLS_ENTRY);
	if (savedTools?.type === "custom" && !Value.Check(WorkerToolsSchema, savedTools.data))
		throw new Error("Invalid persisted worker tool configuration");
	const registered = new Set(root.getAllTools().map((tool) => tool.name));
	const recorded =
		savedTools?.type === "custom" && Value.Check(WorkerToolsSchema, savedTools.data) ? savedTools.data.tools : [];
	const workerTools = new Set(
		[...recorded, ...root.getActiveToolNames()].filter(
			(name) => registered.has(name) && !["delegate", "tasks", "agent_message", "subagent"].includes(name),
		),
	);
	if (workerTools.has("read")) {
		for (const name of ["grep", "find", "ls"]) if (registered.has(name)) workerTools.add(name);
	}
	let recordedTools = JSON.stringify([...workerTools].sort());
	root.sessionManager.appendCustomEntry(WORKER_TOOLS_ENTRY, { tools: [...workerTools] });
	let scheduler: TaskScheduler | undefined;
	const getScheduler = () => {
		if (!scheduler) throw new Error("Orchestrator is not initialized");
		return scheduler;
	};
	const getWorkerTools = () =>
		[
			...new Set([
				...workerTools,
				...root
					.getAllTools()
					.filter((tool) => tool.exposure === "codemode" || tool.exposure === "deferred")
					.map((tool) => tool.name),
			]),
		].filter((name) => !["subagent", "delegate", "tasks", "agent_message", "ask", "create_goal"].includes(name));
	const { host } = await createSessionHost({
		session: root,
		agentDir: options.agentDir,
		childResources: options.childResources,
		createChildSession: options.createChildSession,
		registerSubagentTool: false,
		restore: false,
		childToolNames: getWorkerTools,
		childCustomTools: (id) => [createAgentMessageTool(getScheduler, id)],
	});
	const removeRootToolGuard = root.addToolCallGuard((name) =>
		isOrchestratorTool(name)
			? undefined
			: "The root conversation is an orchestrator. Delegate implementation and verification to a worker.",
	);
	const refreshTools = () => {
		for (const name of root.getActiveToolNames()) if (!isOrchestratorTool(name)) workerTools.add(name);
		const next = JSON.stringify([...workerTools].sort());
		if (next !== recordedTools) {
			root.sessionManager.appendCustomEntry(WORKER_TOOLS_ENTRY, { tools: [...workerTools] });
			recordedTools = next;
		}
		root.setActiveToolsByName([
			...new Set([
				...root.getActiveToolNames().filter(isOrchestratorTool),
				...[...workerTools].filter(isOrchestratorTool),
			]),
		]);
	};
	try {
		scheduler = new TaskScheduler({
			...options.limits,
			host,
			root,
			getWorkerTools,
			configureAgent: (agent, task) => {
				const tools = new Set([...childRoleTools(task.request.role, getWorkerTools), "agent_message"]);
				if (!agent.getAllTools().some((tool) => tool.name === "agent_message")) {
					agent.registerCustomTool(createAgentMessageTool(getScheduler, agent.sessionId));
				}
				agent.setActiveToolsByName(agent.getActiveToolNames().filter((name) => tools.has(name)));
			},
		});
		root.registerCustomTool(createDelegateTool(getScheduler));
		root.registerCustomTool(createTasksTool(getScheduler));
		root.registerCustomTool(createAgentMessageTool(getScheduler, root.sessionId));
		refreshTools();
		await scheduler.restore();
		return {
			scheduler,
			refreshTools,
			async dispose() {
				removeRootToolGuard();
				await getScheduler().dispose();
			},
		};
	} catch (error) {
		removeRootToolGuard();
		if (scheduler) await scheduler.dispose();
		else await host.dispose();
		throw error;
	}
}
