import { Type } from "typebox";
import { Value } from "typebox/value";
import { getAgentDir } from "../config.ts";
import type { AgentRole } from "./agent-roles.ts";
import type { AgentSession } from "./agent-session.ts";
import { runChildExec } from "./child-exec.ts";
import type { ToolDefinition } from "./extensions/types.ts";
import { createToolNameMatcher } from "./mcp-servers.ts";
import { createMergeQueue } from "./merge-queue.ts";
import { PlannerPlanStore, plannerPlanActions } from "./planner-plan.ts";
import { createSchedulerGateway } from "./scheduler-gateway.ts";
import { createOrchestratorMergesTool, type MergeQueue } from "./tools/merges.ts";

const TERMINAL_STATUSES = new Set(["completed", "failed", "cancelled", "interrupted", "stalled"]);

function isTerminalStatus(status: string): boolean {
	return TERMINAL_STATUSES.has(status);
}

import { type DeleteNodeHost, type DeleteResult, type DeleteTarget, deleteNode } from "./delete-node.ts";
import { ScoutFindingsStore, scoutFindingActions } from "./scout-findings.ts";
import { type CreateSessionHostOptions, createSessionHost } from "./session-host-sdk.ts";
import { applyToolModifiers, isToolModifier } from "./settings-manager.ts";
import { TaskDispatcher } from "./task-bridge.ts";
import type { TaskSchedulerEvent } from "./task-scheduler.ts";
import {
	childRoleTools,
	isOrchestratorTool,
	type ResolvedPlannerStep,
	TaskScheduler,
	type TaskSchedulerOptions,
} from "./task-scheduler.ts";
import { TaskStore } from "./task-store.ts";
import type { PendingItem } from "./task-tree.ts";
import { createChildExecTool } from "./tools/child-exec.ts";
import {
	type ChildObserveCapabilityProvider,
	type ChildRolePolicy,
	createChildObserveTool,
} from "./tools/child-observe.ts";
import { createTaskSubagentTool, createTasksTool } from "./tools/delegate.ts";
import {
	createOrchestratorCommandTool,
	createOrchestratorExpectationTool,
	createOrchestratorNoteTool,
	createOrchestratorReadTool,
	createOrchestratorReportTool,
} from "./tools/orchestrator.ts";
import { createPlannerPlanTool } from "./tools/planner-plan.ts";
import { createFindingsTool } from "./tools/scout-findings.ts";
import { createValidationTool } from "./tools/validation.ts";
import { createWorktreeControlSurface, createWorktreeTool, type WorktreeControlSurface } from "./tools/worktree.ts";
import { WorktreeManager } from "./worktree-manager.ts";

const WORKER_TOOLS_ENTRY = "vanora.orchestrator.worker-tools";
const WorkerToolsSchema = Type.Object({ tools: Type.Array(Type.String()) });

interface PlannerArtifactSnapshot {
	title: string;
	path: string;
	updatedAt: string;
	goal: string;
	evidence: string[];
	markdown: string;
	steps: Array<
		ResolvedPlannerStep["step"] & {
			readiness: ResolvedPlannerStep["status"];
			rootDecisionIds: string[];
		}
	>;
	rootDecisions: ResolvedPlannerStep["rootDecisions"];
}

function asPlannerArtifact(value: unknown, path: string): PlannerArtifactSnapshot | undefined {
	if (!value || typeof value !== "object") return undefined;
	const artifact = value as PlannerArtifactSnapshot;
	if (
		artifact.path !== path ||
		typeof artifact.goal !== "string" ||
		typeof artifact.markdown !== "string" ||
		!Array.isArray(artifact.steps) ||
		!Array.isArray(artifact.rootDecisions)
	)
		return undefined;
	return artifact;
}

function childHostTools(role: AgentRole): string[] {
	return ["orchestrator_report", "findings", "planner_plan", ...(role === "reviewer" ? ["validation"] : [])];
}

function getChildRolePolicy(role: AgentRole, getWorkerTools: () => string[]): ChildRolePolicy {
	return {
		role,
		allowedToolNames: [...new Set([...childRoleTools(role, getWorkerTools), ...childHostTools(role)])],
		actionRules: [
			{ toolName: "findings", allowedActions: [...scoutFindingActions(role)] },
			{ toolName: "planner_plan", allowedActions: [...plannerPlanActions(role)] },
		],
	};
}

/**
 * Whether the root tool selection leaves the `tasks` tool enabled. Interactive mode uses this
 * before loading orchestration bindings; a filtered-out task tool means a normal agent session.
 */
export function isOrchestrationEnabled(options: {
	tools?: string[];
	excludeTools?: string[];
	noTools?: "all" | "builtin";
}): boolean {
	const requiredTools = ["tasks", "subagents"];
	if (options.excludeTools && requiredTools.some(createToolNameMatcher(options.excludeTools))) return false;
	const modifiers = options.tools?.some(isToolModifier) ? options.tools : undefined;
	if (modifiers) {
		return (
			options.noTools !== "all" || requiredTools.every((name) => applyToolModifiers([], modifiers).includes(name))
		);
	}
	if (options.tools === undefined) return options.noTools !== "all";
	const matches = createToolNameMatcher(options.tools);
	return requiredTools.every(matches);
}

export interface OrchestratorOptions {
	session: AgentSession;
	agentDir?: string;
	childResources?: CreateSessionHostOptions["childResources"];
	createChildSession?: CreateSessionHostOptions["createChildSession"];
	limits?: Pick<TaskSchedulerOptions, "maxDispatches" | "maxMessages">;
	resolveWorktree?: TaskSchedulerOptions["resolveWorktree"];
	resolvePlannerStep?: TaskSchedulerOptions["resolvePlannerStep"];
}

/** One task of the three-layer model as the sidebar needs it. */
export interface TaskTreeSnapshot {
	taskId: string;
	/** The request this task serves; for a lead-owned task this is the lead assignment id. */
	requestId: string;
	title: string;
	phase: string;
	done: number;
	total: number;
	worktrees: {
		worktreeId: string;
		/** The worktree's human name; ids stay internal. */
		worktreeName?: string;
		subtasks: { id: string; role: string; state: string; assignmentId?: string; attempt: number }[];
	}[];
}

export interface Orchestrator {
	scheduler: TaskScheduler;
	/** Delete a task, a worktree or a sub agent; the same rules the command tool enforces. */
	deleteNode(target: DeleteTarget): Promise<DeleteResult>;
	/** The sub agent an assignment runs, so a sidebar row can be deleted. */
	subtaskForAssignment(assignmentId: string): string | undefined;
	/** Every task tree the orchestrator owns, root and lead alike. */
	taskTrees?(): TaskTreeSnapshot[];
	/** Human name of a worktree; ids are internal. */
	worktreeName?(id: string): string | undefined;
	refreshWorktreeNames?(): Promise<void>;
	/** Decisions waiting on the user across those trees, each with the lead assignment that asked. */
	pendingItems?(): { ownerId: string; item: PendingItem }[];
	/** Decisions waiting on the user across those trees. */
	pendingDecisions?(): number;
	/** Answer a decision and hand it to the lead that asked. */
	answerPending?(pendingId: string, answer: string): Promise<void>;
	/** Read and manage registered worktrees through scheduler-aware lifecycle guards. */
	worktrees?: WorktreeControlSurface;
	/** Capture newly registered worker tools, then keep the root on its orchestration loadout. */
	refreshTools(): void;
	dispose(): Promise<void>;
}

/** Adopt an existing conversation without sharing its history or extension runtime with children. */
export async function createOrchestrator(options: OrchestratorOptions): Promise<Orchestrator> {
	const root = options.session;
	if (!root.isToolAllowed("tasks") || !root.isToolAllowed("subagents")) {
		throw new Error(
			"createOrchestrator requires the tasks and subagent tools; --tools, --exclude-tools, or --no-tools filtered one out",
		);
	}
	let worktreeManager: WorktreeManager | undefined;
	try {
		worktreeManager = await WorktreeManager.open({
			repoPath: root.sessionManager.getCwd(),
			sessionId: root.sessionId,
		});
	} catch (error) {
		if (!(error instanceof Error) || !error.message.startsWith("Not a Git worktree:")) throw error;
	}
	const managedWorktrees = worktreeManager;
	const resolveWorktree =
		options.resolveWorktree ?? (managedWorktrees ? (id: string) => managedWorktrees.resolveWorktree(id) : undefined);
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
			(name) => registered.has(name) && !["delegate", "tasks", "subagents"].includes(name),
		),
	);
	if (workerTools.has("read")) {
		for (const name of ["grep", "find", "ls"]) if (registered.has(name)) workerTools.add(name);
	}
	let recordedTools = JSON.stringify([...workerTools].sort());
	root.sessionManager.appendCustomEntry(WORKER_TOOLS_ENTRY, { tools: [...workerTools] });
	let scheduler: TaskScheduler | undefined;
	/** Tasks a lead owns; the root task store holds whatever the root created itself. */
	const leadStores = new Map<string, TaskStore>();
	const leadDispatchers = new Map<string, TaskDispatcher>();
	/** Verdicts a reviewer reported during its turn; the harness applies them once it completes. */
	const pendingVerdicts = new Map<
		string,
		{
			ownerId: string;
			subtaskId: string;
			verdict: "passed" | "issues_found" | "incomplete";
			scope: string[];
			evidence: { claim: string; validationCallId?: string }[];
			notRun: string[];
		}
	>();
	const currentBranchId = () => root.sessionManager.getLeafId() ?? root.sessionId;
	const findingsStore = new ScoutFindingsStore({
		sessionManager: root.sessionManager,
		ownerId: root.sessionId,
		getBranchId: currentBranchId,
	});
	const planStore = new PlannerPlanStore({
		sessionManager: root.sessionManager,
		projectCwd: root.sessionManager.getCwd(),
		ownerId: root.sessionId,
		getBranchId: currentBranchId,
	});
	const rootPlanIdentity = () => ({
		role: "orchestrator" as const,
		ownerId: root.sessionId,
		branchId: currentBranchId(),
		agentId: root.sessionId,
		assignmentId: "root",
	});
	const inspectPlannerArtifact = (path: string) =>
		asPlannerArtifact(planStore.inspect(rootPlanIdentity(), path), path);
	const resolvePlannerStep =
		options.resolvePlannerStep ??
		(async (path: string, stepId: string): Promise<ResolvedPlannerStep | undefined> => {
			const artifact = inspectPlannerArtifact(path);
			const step = artifact?.steps.find((candidate) => candidate.id === stepId);
			if (!artifact || !step) return undefined;
			const decisionIds = new Set(step.rootDecisionIds);
			return {
				status: step.readiness,
				step,
				rootDecisions: artifact.rootDecisions.filter((decision) => decisionIds.has(decision.id)),
			};
		});
	const getScheduler = () => {
		if (!scheduler) throw new Error("Orchestrator is not initialized");
		return scheduler;
	};
	const childIdentity = (agentId: string) => {
		const task = getScheduler().activeAttemptForAgent(agentId);
		if (!task) throw new Error("Child has no active attempt bound to the current root navigation");
		return {
			role: task.request.role,
			ownerId: root.sessionId,
			branchId: currentBranchId(),
			agentId,
			assignmentId: task.id,
		};
	};
	const activeAssignment = (agentId: string) => {
		const task = getScheduler().activeAttemptForAgent(agentId);
		if (task && (task.request.role !== "reviewer" || !task.agentId))
			throw new Error("Validation requires the active reviewer task attempt");
		return task;
	};
	const childValidationTool = (agentId: string) =>
		createValidationTool(root.sessionManager.getCwd(), {
			getIdentity: () => {
				const active = activeAssignment(agentId);
				if (!active) return undefined;
				return {
					ownerId: active.ownerId,
					assignmentId: active.id,
					agentId: active.agentId!,
					attempt: active.attempt,
					...(active.worktreeId ? { worktreeId: active.worktreeId } : {}),
					anchorId: active.anchorId,
					navigationGeneration: root.sessionManager.getNavigationGeneration(),
				};
			},
			resolveWorktree,
			onResult: (fact) => {
				const active = activeAssignment(agentId);
				if (active) getScheduler().recordValidation(active.id, fact);
			},
		});
	const childToolDefinitions = new Map<string, Map<string, ToolDefinition>>();
	const getWorkerTools = () =>
		[
			...new Set([
				...workerTools,
				...root
					.getAllTools()
					.filter((tool) => tool.exposure === "codemode" || tool.exposure === "deferred")
					.map((tool) => tool.name),
			]),
		].filter((name) => !["subagents", "delegate", "tasks", "ask", "create_goal"].includes(name));
	const { host } = await createSessionHost({
		session: root,
		agentDir: options.agentDir,
		childResources: options.childResources,
		createChildSession: options.createChildSession,
		registerSubagentTool: false,
		restore: false,
		childToolNames: getWorkerTools,
	});
	const removeRootToolGuard = root.addToolCallGuard((name) =>
		isOrchestratorTool(name)
			? undefined
			: "The root conversation is an orchestrator with orchestration-only tools. Delegate repository investigation to a scout, plan writing to a planner, and implementation or verification to a worker or reviewer.",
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
			statusDir: getAgentDir(),
			resolveWorktree,
			resolvePlannerStep,
			host,
			root,
			settingsManager: root.settingsManager,
			getWorkerTools,
			archiveScoutReport: (task) => {
				if (!task.agentId || !task.result) return;
				if (!new Set(["completed", "failed", "cancelled", "interrupted"]).has(task.status)) return;
				if (!scheduler?.list().some((current) => current.id === task.id && current.agentId === task.agentId))
					return;
				const reportCharacters = Array.from(task.result);
				const chunkSize = 12000;
				const chunkCount = Math.ceil(reportCharacters.length / chunkSize);
				const reportId = `${task.id}:${task.attempt}`;
				for (let index = 0; index < chunkCount; index++) {
					const reportText = reportCharacters.slice(index * chunkSize, (index + 1) * chunkSize).join("");
					const finding =
						task.status === "completed"
							? reportText
							: `[Partial execution material; status=${task.status}, not a completed scout conclusion.]\n${reportText}`;
					findingsStore.append(
						{
							role: "scout",
							ownerId: root.sessionId,
							branchId: currentBranchId(),
							agentId: task.agentId,
							assignmentId: task.id,
						},
						{
							topic: `Scout report: ${task.request.task.slice(0, 400)}`,
							paths: [],
							finding,
							evidence: [
								`Automatically archived from scout output; status=${task.status}`,
								`assignmentId=${task.id}`,
								`attempt=${task.attempt}`,
								`reportId=${reportId}`,
								`chunk=${index}/${chunkCount}`,
							],
							sourceAttempt: task.attempt,
							sourceStatus: task.status,
							reportId,
							chunkIndex: index,
							chunkCount,
							archiveKey: `scout:${task.id}:${task.attempt}:${index}`,
						},
					);
				}
			},
			configureAgent: (agent, task) => {
				const definitions = childToolDefinitions.get(agent.sessionId) ?? new Map<string, ToolDefinition>();
				childToolDefinitions.set(agent.sessionId, definitions);
				const ensureTool = (name: string, create: () => ToolDefinition) => {
					const expected = definitions.get(name) ?? create();
					definitions.set(name, expected);
					if (agent.getToolDefinition(name) !== expected) agent.registerHostTool(expected);
					if (agent.getToolDefinition(name) !== expected)
						throw new Error(`Host-owned tool ${name} is not the active trusted implementation`);
				};
				const identity = () => childIdentity(agent.sessionId);
				if (task.request.role !== "lead") {
					// A child reports about the subtask it runs; the lead store that owns it is resolved
					// from the session id, so the bind does not depend on creation order.
					const owner = () => {
						for (const dispatcher of leadDispatchers.values()) {
							const subtask = dispatcher.subtaskByAgent(agent.sessionId);
							if (subtask) return { store: dispatcher.ownerStore(), subtaskId: subtask.id };
						}
						return undefined;
					};
					ensureTool("orchestrator_report", () =>
						createOrchestratorReportTool({
							store: taskStore,
							resolveStore: () => owner()?.store,
							resolveSubtaskId: () => owner()?.subtaskId,
							recordVerdict: (verdict) => {
								const holder = ownerOfSubtask(verdict.subtaskId);
								const assignmentId = holder?.dispatcher.assignmentFor(verdict.subtaskId);
								if (!holder || !assignmentId)
									throw new Error("This subtask has no scheduler assignment to review");
								pendingVerdicts.set(assignmentId, { ownerId: holder.ownerId, ...verdict });
							},
						}),
					);
				}
				const findingActions =
					task.request.role === "scout"
						? (["write", "list", "search", "inspect"] as const)
						: (["list", "search", "inspect"] as const);
				ensureTool("findings", () => createFindingsTool(findingsStore, identity, findingActions));
				ensureTool("planner_plan", () =>
					createPlannerPlanTool(planStore, identity, plannerPlanActions(task.request.role)),
				);
				if (task.request.role === "scout" || task.request.role === "reviewer") {
					const workspace = agent.sessionManager.getCwd();
					ensureTool("child_exec", () => createChildExecTool(workspace));
				}
				if (task.request.role === "lead") {
					const leadStore = new TaskStore();
					leadStores.set(task.id, leadStore);
					const leadTask = leadStore.addTask({ requestId: task.id, title: task.request.task.slice(0, 120) });
					const dispatcher = new TaskDispatcher(
						leadStore,
						createSchedulerGateway(() => {
							if (!scheduler) throw new Error("a lead needs a scheduler to dispatch a subtask");
							return scheduler;
						}),
					);
					leadDispatchers.set(task.id, dispatcher);
					let stopListening: (() => void) | undefined;
					stopListening = scheduler?.subscribe((event) => {
						if (event.type !== "task") return;
						if (event.task.id === task.id && isTerminalStatus(event.task.status)) {
							stopListening?.();
							return;
						}
						dispatcher.finish(event.task);
					});
					ensureTool("orchestrator_read", () => createOrchestratorReadTool({ store: leadStore }));
					ensureTool("orchestrator_command", () =>
						createOrchestratorCommandTool({
							store: leadStore,
							dispatch: (input) => dispatcher.dispatch({ ...input, taskId: input.taskId || leadTask.id }),
							stopSubtask: (subtaskId) => dispatcher.stop(subtaskId).then(() => undefined),
						}),
					);
					ensureTool("orchestrator_expectation", () => createOrchestratorExpectationTool({ store: leadStore }));
					ensureTool("orchestrator_note", () => createOrchestratorNoteTool({ store: leadStore }));
				}
				ensureTool("validation", () => childValidationTool(agent.sessionId));
				const policy = getChildRolePolicy(task.request.role, getWorkerTools);
				const tools = new Set(policy.allowedToolNames);
				const requiredTools = childHostTools(task.request.role);
				agent.addToolCallGuard((name) => {
					const activeTask = getScheduler().activeAttemptForAgent(agent.sessionId);
					if (!activeTask || getScheduler().getChildAttemptState(activeTask) !== "active_attempt")
						return "Child tool calls require an active task attempt bound to the current root navigation.";
					const expected = definitions.get(name);
					if (expected && agent.getToolDefinition(name) !== expected)
						return `Host-owned tool ${name} no longer matches its trusted implementation.`;
					return !tools.has(name) ? `Tool ${name} is not available to ${task.request.role} tasks.` : undefined;
				});
				agent.setActiveToolsByName(
					[...new Set([...agent.getActiveToolNames(), ...requiredTools])].filter(
						(name) => tools.has(name) && agent.getAllTools().some((tool) => tool.name === name),
					),
				);
			},
		});
		const applyPendingVerdict = (event: TaskSchedulerEvent) => {
			if (event.type !== "task" || event.task.status !== "completed") return;
			const pending = pendingVerdicts.get(event.task.id);
			if (!pending) return;
			pendingVerdicts.delete(event.task.id);
			try {
				scheduler!.recordReviewOutcome(
					event.task.id,
					pending.verdict,
					pending.scope,
					pending.evidence,
					pending.notRun,
				);
				// A passing review of a rebased branch is exactly what the landing gate waits for.
				if (pending.verdict === "passed") {
					const owner = leadStores.get(pending.ownerId);
					// Only this subtask's own task can be released; other landings keep their state.
					const reviewed = owner?.requireSubtask(pending.subtaskId);
					if (owner && reviewed) {
						for (const landing of owner.listLandings()) {
							if (landing.taskId !== reviewed.taskId || landing.state !== "rebased") continue;
							owner.updateLanding(landing.id, { state: "checked", checkedAt: Date.now() });
						}
					}
				}
			} catch (error) {
				// A verdict that cannot be recorded is a decision for the user, not a silent drop.
				leadDispatchers
					.get(pending.ownerId)
					?.ownerStore()
					.addPending({
						category: "acceptance",
						question: `Review verdict could not be recorded: ${error instanceof Error ? error.message : String(error)}`,
						options: [],
						blocking: "task",
					});
			}
		};
		scheduler.subscribe((event) => applyPendingVerdict(event));
		/** The lead that owns a subtask, so a reviewer's verdict reaches its own store. */
		const ownerOfSubtask = (subtaskId: string) => {
			for (const [ownerId, dispatcher] of leadDispatchers) {
				const found = dispatcher
					.ownerStore()
					.allTasks()
					.flatMap((task) => dispatcher.ownerStore().subtasksOf(task.id))
					.find((candidate) => candidate.id === subtaskId);
				if (found) return { ownerId, dispatcher, subtask: found };
			}
			return undefined;
		};
		const taskStore = new TaskStore();
		root.registerCustomTool(
			createOrchestratorReadTool({
				store: taskStore,
				// Leads own their task trees; the root reads across all of them.
				crossStore: {
					tasks: () =>
						[taskStore, ...leadStores.values()].flatMap((store) =>
							store.allTasks().filter((task) => task.phase !== "done" && task.phase !== "abandoned"),
						),
					pending: () =>
						[taskStore, ...leadStores.values()].flatMap((store) =>
							store.openPending().map((item) => ({ ...item })),
						),
				},
			}),
		);
		/** Set once the worktree branch runs; landing needs a worktree manager. */
		let mergeQueue: MergeQueue | undefined;
		const deleteHost: DeleteNodeHost & {
			requestLanding: (landingId: string) => Promise<void>;
			rebaseLanding: (landingId: string) => Promise<{ state: string }>;
			approveLanding: (landingId: string) => Promise<{ commit: string }>;
		} = {
			store: taskStore,
			// A lead owns its task tree in its own store; deletion has to look across all of them.
			lookupTask: (taskId) => {
				for (const store of leadStores.values()) {
					if (store.allTasks().some((task) => task.id === taskId)) return { store, taskId };
				}
				return undefined;
			},
			lookupSubtask: (subtaskId) => {
				for (const store of leadStores.values()) {
					const task = store
						.allTasks()
						.find((candidate) => store.subtasksOf(candidate.id).some((subtask) => subtask.id === subtaskId));
					if (task) return { store, subtaskId };
				}
				return undefined;
			},
			stopSubtask: async (subtaskId) => {
				for (const dispatcher of leadDispatchers.values()) {
					await dispatcher.stop(subtaskId).catch(() => undefined);
				}
			},
			removeWorktree: worktreeManager
				? async (worktreeId) => {
						if (getScheduler().isWorktreeInUse(worktreeId))
							throw new Error(`Worktree ${worktreeId} is still used by a running assignment`);
						await worktreeManager.remove(worktreeId);
					}
				: undefined,
			cancelTask: async (requestId) => {
				if (
					getScheduler()
						.list()
						.some((assignment) => assignment.id === requestId)
				) {
					await getScheduler().cancel(requestId);
				}
			},
			// Two human gates: admit the reviewed branch, rebase it, then land the re-reviewed tree.
			requestLanding: async (landingId) => {
				if (!mergeQueue) throw new Error("Admitting a branch needs worktrees");
				await mergeQueue.request(landingId);
			},
			rebaseLanding: async (landingId) => {
				if (!mergeQueue) throw new Error("Rebasing a branch needs worktrees");
				const rebased = await mergeQueue.rebase(landingId);
				return { state: rebased.state };
			},
			approveLanding: async (landingId) => {
				if (!mergeQueue) throw new Error("Landing a branch needs worktrees");
				return mergeQueue.land(landingId);
			},
		};
		root.registerCustomTool(
			createOrchestratorCommandTool({
				...deleteHost,
				// A task owns one worktree and one lead; the lead then dispatches everything inside it.
				createTask: async (input) => {
					const title = input.title.slice(0, 120);
					const worktreeId =
						input.worktreeId ?? (worktreeManager ? (await worktreeManager.create({ name: title })).id : "root");
					if (worktreeManager) await worktreeManager.refreshNames();
					const assignment = await getScheduler().createAssignment({
						role: "lead",
						task: title,
						title,
						worktreeId,
						assignmentPacket: { role: "lead", objective: title },
					});
					await getScheduler().sendAssignment(assignment.id);
					return { worktreeId, assignmentId: assignment.id };
				},
			}),
		);
		root.registerCustomTool(createOrchestratorExpectationTool({ store: taskStore }));
		root.registerCustomTool(
			createTaskSubagentTool(getScheduler, { requireWorktreeId: worktreeManager !== undefined }),
		);
		root.registerCustomTool(createTasksTool(getScheduler, (path) => inspectPlannerArtifact(path)));

		const capabilityProvider: ChildObserveCapabilityProvider = {
			getRolePolicy: (role) => getChildRolePolicy(role, getWorkerTools),
			getAttemptState: (task) => getScheduler().getChildAttemptState(task),
			getRootTools: () => root.getAllTools(),
		};
		root.registerCustomTool(createChildObserveTool(host, scheduler, capabilityProvider));
		root.registerCustomTool(
			createFindingsTool(
				findingsStore,
				() => ({
					role: "orchestrator",
					ownerId: root.sessionId,
					branchId: currentBranchId(),
					agentId: root.sessionId,
					assignmentId: "root",
				}),
				["list", "search", "inspect"],
			),
		);
		root.registerCustomTool(createPlannerPlanTool(planStore, rootPlanIdentity, plannerPlanActions("orchestrator")));
		let worktrees: WorktreeControlSurface | undefined;
		if (worktreeManager) {
			mergeQueue = createMergeQueue({
				store: taskStore,
				stores: () => [taskStore, ...leadStores.values()],
				worktrees: worktreeManager,
				mainlineId: "root",
				...(root.settingsManager.getSettings().validation?.fullCheck?.length
					? { fullCheck: root.settingsManager.getSettings().validation!.fullCheck }
					: {}),
				run: async (argv, cwd) => {
					const result = runChildExec({ argv, cwd });
					return { exitCode: result.exitCode, output: result.refused ?? result.output };
				},
				cwdOf: async (id) => (await worktreeManager.resolveWorktree(id))?.cwd ?? root.sessionManager.getCwd(),
			});
			worktrees = createWorktreeControlSurface(worktreeManager, {
				isWorktreeInUse: (id) => getScheduler().isWorktreeInUse(id),
			});
			root.registerCustomTool(createWorktreeTool(worktrees));
			root.registerCustomTool(createOrchestratorMergesTool(mergeQueue!));
		}
		refreshTools();
		await scheduler.restore();
		return {
			scheduler,
			deleteNode: (target) => deleteNode(deleteHost, target),
			worktreeName: (id) => (id === "root" ? "root" : worktreeManager?.cachedName(id)),
			refreshWorktreeNames: async () => {
				await worktreeManager?.refreshNames();
			},
			subtaskForAssignment: (assignmentId) => {
				for (const dispatcher of leadDispatchers.values()) {
					const subtaskId = dispatcher.subtaskFor(assignmentId);
					if (subtaskId) return subtaskId;
				}
				return undefined;
			},
			pendingItems: () =>
				[["", taskStore] as const, ...leadStores].flatMap(([ownerId, store]) =>
					store.openPending().map((item) => ({ ownerId, item })),
				),
			pendingDecisions: () =>
				[taskStore, ...leadStores.values()].reduce((sum, store) => sum + store.openPending().length, 0),
			answerPending: async (pendingId, answer) => {
				for (const [ownerId, store] of leadStores) {
					const item = store.openPending().find((candidate) => candidate.id === pendingId);
					if (!item) continue;
					store.answerPending(pendingId, answer);
					await getScheduler().sendAssignment(ownerId, `Decision on "${item.question}": ${answer}`);
					return;
				}
				throw new Error(`Unknown pending decision: ${pendingId}`);
			},
			taskTrees: () => {
				const worktreeNames = new Map<string, string>([["root", "root"]]);
				const trees: TaskTreeSnapshot[] = [];
				for (const [ownerId, store] of [["", taskStore] as const, ...leadStores]) {
					const dispatcher = leadDispatchers.get(ownerId);
					for (const task of store.allTasks()) {
						const subtasks = store.subtasksOf(task.id);
						// One worktree per task: every subtask works in the task's worktree.
						const worktreeId = task.worktreeId ?? subtasks[0]?.worktreeId ?? "root";
						const agents = subtasks.map((subtask) => {
							const assignmentId = dispatcher?.assignmentFor(subtask.id);
							return {
								id: subtask.id,
								role: subtask.role,
								state: subtask.state,
								...(assignmentId ? { assignmentId } : {}),
								attempt: subtask.attempt,
							};
						});
						trees.push({
							taskId: task.id,
							requestId: task.requestId,
							title: task.title,
							phase: task.phase,
							done: subtasks.filter((subtask) => subtask.state === "succeeded").length,
							total: subtasks.length,
							worktrees: [
								{
									worktreeId,
									...(worktreeNames.get(worktreeId) ? { worktreeName: worktreeNames.get(worktreeId)! } : {}),
									subtasks: agents,
								},
							],
						});
					}
				}
				return trees;
			},
			...(worktrees ? { worktrees } : {}),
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
