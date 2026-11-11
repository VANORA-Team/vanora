import { Type } from "typebox";
import { Value } from "typebox/value";
import { getAgentDir } from "../config.ts";
import type { AgentRole } from "./agent-roles.ts";
import type { AgentSession } from "./agent-session.ts";
import { runChildExec } from "./child-exec.ts";
import { type DeleteNodeHost, type DeleteResult, type DeleteTarget, deleteNode } from "./delete-node.ts";
import type { ToolDefinition } from "./extensions/types.ts";
import { createToolNameMatcher } from "./mcp-servers.ts";
import { createMergeQueue, type MergeQueue } from "./merge-queue.ts";
import { PlannerPlanStore, plannerPlanActions } from "./planner-plan.ts";
import { createSchedulerGateway } from "./scheduler-gateway.ts";
import { ScoutFindingsStore, scoutFindingActions } from "./scout-findings.ts";
import { type CreateSessionHostOptions, createSessionHost } from "./session-host-sdk.ts";
import { applyToolModifiers, isToolModifier } from "./settings-manager.ts";
import { createSupervisor, type HealthFact, type Supervisor } from "./supervisor.ts";
import { TaskDispatcher } from "./task-bridge.ts";
import type { TaskSchedulerEvent } from "./task-scheduler.ts";
import {
	childRoleTools,
	isOrchestratorTool,
	type ResolvedPlannerStep,
	type TaskRequest,
	TaskScheduler,
	type TaskSchedulerOptions,
} from "./task-scheduler.ts";
import { TaskStore } from "./task-store.ts";
import { STORE_ENTRY, STORE_VERSION } from "./task-store-schema.ts";
import { inFlight, type Landing, type PendingItem, TASK_LIMIT } from "./task-tree.ts";
import { createChildExecTool } from "./tools/child-exec.ts";
import {
	type ChildObserveCapabilityProvider,
	type ChildRolePolicy,
	createChildObserveTool,
} from "./tools/child-observe.ts";
import { createJobKillTool, createJobListTool, createJobOutputTool } from "./tools/jobs.ts";
import {
	buildPacket,
	createLeadOrchestratorTools,
	createOrchestratorReportTool,
	createRootOrchestratorTools,
	type OrchestratorToolHost,
} from "./tools/orchestrator.ts";
import { createPlannerPlanTool } from "./tools/planner-plan.ts";
import { createFindingsTool } from "./tools/scout-findings.ts";
import { createSubagentTool } from "./tools/subagent.ts";
import { createToolDefinitionFromAgentTool } from "./tools/tool-definition-wrapper.ts";
import { createValidationTool } from "./tools/validation.ts";
import { createWorktreeControlSurface, createWorktreeTool, type WorktreeControlSurface } from "./tools/worktree.ts";
import { WorktreeManager } from "./worktree-manager.ts";

const WORKER_TOOLS_ENTRY = "vanora.orchestrator.worker-tools";
/** Answers that mean “the user confirmed the expectation”; only these freeze a task. */
const CONFIRM_ANSWERS = new Set(["确认", "confirm", "confirmed", "yes", "y", "是", "ok", "同意", "批准"]);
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
	return [
		"orchestrator_report",
		"findings",
		"planner_plan",
		...(role === "reviewer" ? ["validation"] : []),
		// Host-owned, installed by configureAgent for scout/reviewer; must be forced active here or
		// the activation union below never contains them (registration alone does not activate a tool).
		...(role === "scout" || role === "reviewer" ? ["child_exec", "job_output", "job_kill", "job_list"] : []),
	];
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
 * Whether the root tool selection leaves the task-creation tool enabled. Interactive mode uses
 * this before loading orchestration bindings; a filtered-out tool means a normal agent session.
 */
export function isOrchestrationEnabled(options: {
	tools?: string[];
	excludeTools?: string[];
	noTools?: "all" | "builtin";
}): boolean {
	const requiredTool = "orchestrator_task_create";
	if (options.excludeTools && createToolNameMatcher(options.excludeTools)(requiredTool)) return false;
	const modifiers = options.tools?.some(isToolModifier) ? options.tools : undefined;
	if (modifiers) {
		return options.noTools !== "all" || applyToolModifiers([], modifiers).includes(requiredTool);
	}
	if (options.tools === undefined) return options.noTools !== "all";
	return createToolNameMatcher(options.tools)(requiredTool);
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
	/** The lead assignment that owns the task; the sidebar's task row opens its session. */
	leadAssignmentId?: string;
	title: string;
	phase: string;
	done: number;
	total: number;
	/**
	 * When the task started costing: the expectation freeze, or creation for a task still drafting.
	 * `endedAt` is fixed once the phase settles, undefined while it can still run.
	 */
	startedAt: number;
	endedAt?: number;
	worktrees: {
		worktreeId: string;
		/** The worktree's human name; ids stay internal. */
		worktreeName?: string;
		subtasks: {
			id: string;
			role: string;
			state: string;
			assignmentId?: string;
			attempt: number;
			/** The plan step (worker) or reviewed subtask (reviewer) it acts on. */
			ref?: string;
		}[];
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
	/** Decisions waiting on the user across those trees, each with the session that owns them. */
	pendingItems?(): { ownerId: string; item: PendingItem }[];
	/** Answered decisions oldest first, excluding superseded ones; optionally for one task. */
	answeredPending?(taskId?: string): PendingItem[];
	/** One status row per unfinished task, for the root's task_state payload. */
	taskStates?(): {
		taskId: string;
		title: string;
		phase: string;
		expectationFrozen: boolean;
		done: number;
		total: number;
		leadInterrupted: boolean;
		/** The lead or any of its subtasks is running or queued. */
		working: boolean;
	}[];
	/** Supervisor facts: what is stuck and where, with source and sampling time. */
	healthFacts?(): HealthFact[];
	/** Watchdog notices meant for the human (same anomaly unhandled twice). */
	subscribeNotices?(listener: (notice: { taskId?: string; text: string }) => void): () => void;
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
	if (!root.isToolAllowed("orchestrator_task_create")) {
		throw new Error(
			"createOrchestrator requires the orchestrator_task_create tool; --tools, --exclude-tools, or --no-tools filtered it out",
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
	/** The session's one task store: every task, subtask, branch and pending item lives here. */
	const taskStore = TaskStore.restore(root.sessionManager.getEntries(), root.sessionId, (seq, ops) => {
		root.sessionManager.appendCustomEntry(STORE_ENTRY, {
			v: STORE_VERSION,
			ownerId: root.sessionId,
			seq,
			// One entry per committed change; restore replays them in seq order.
			ops: structuredClone(ops),
		});
	});
	/** The one dispatcher over the global store; a subtask persists its scheduler assignment id. */
	const dispatcher = new TaskDispatcher(
		taskStore,
		createSchedulerGateway(() => {
			if (!scheduler) throw new Error("Orchestrator is not initialized");
			return scheduler;
		}),
	);
	/** The supervisor watches live assignments for dead sessions, silences and unhandled reports. */
	let supervisor: Supervisor | undefined;
	/** Verdicts a reviewer reported during its turn; the harness applies them once it completes. */
	const pendingVerdicts = new Map<
		string,
		{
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
	/** Create a child tool once and make sure the agent's trusted implementation is the one we hold. */
	const ensureChildTool = (agent: AgentSession, name: string, create: () => ToolDefinition) => {
		const definitions = childToolDefinitions.get(agent.sessionId) ?? new Map<string, ToolDefinition>();
		childToolDefinitions.set(agent.sessionId, definitions);
		const expected = definitions.get(name) ?? create();
		definitions.set(name, expected);
		if (agent.getToolDefinition(name) !== expected) agent.registerHostTool(expected);
		if (agent.getToolDefinition(name) !== expected)
			throw new Error(`Host-owned tool ${name} is not the active trusted implementation`);
	};
	/** Bound inside the scheduler try block below once deleteHost exists; empty until then. */
	let releaseTaskSlot: ((taskId: string) => Promise<void>) | undefined;
	const steerAssignment = async (assignmentId: string, text: string) => {
		await getScheduler().sendAssignment(assignmentId, text, undefined, "steer");
	};
	const assignmentValidations = (assignmentId: string) => {
		try {
			return getScheduler().inspect(assignmentId).validations ?? [];
		} catch {
			return [];
		}
	};
	/** What every orchestration tool shares, root and lead alike; scope is added per session. */
	const toolHost: OrchestratorToolHost = {
		store: taskStore,
		dispatch: (input) => dispatcher.dispatch(input),
		stepFiles: async (plannerPath, stepId) => (await resolvePlannerStep(plannerPath, stepId))?.step.files,
		stopSubtask: (subtaskId) => dispatcher.stop(subtaskId).then(() => undefined),
		resume: async (input) => {
			if (input.subtaskId) {
				const subtask = await dispatcher.resume(input.subtaskId, input.message);
				return { state: subtask.state };
			}
			const task = taskStore.requireTask(input.taskId ?? "");
			if (!task.leadAssignmentId) throw new Error(`Task ${task.id} has no lead assignment to resume`);
			await getScheduler().sendAssignment(task.leadAssignmentId, input.message);
			return { phase: taskStore.requireTask(task.id).phase };
		},
		steer: steerAssignment,
		assignmentValidations,
		onTaskClosed: (taskId) => releaseTaskSlot?.(taskId) ?? Promise.resolve(),
		onSlotReleased: () => releaseTaskSlot?.("") ?? Promise.resolve(),
		// The delivery summary diffs the task's branch against the mainline's branch.
		deliverChangedFiles: worktreeManager
			? async (worktreeId) => {
					if (worktreeId === "root") return [];
					const mainline = await worktreeManager.inspect("root");
					const branch = (await worktreeManager.inspect(worktreeId)).branch;
					if (!mainline.branch || !branch) return [];
					const diff = await runChildExec({
						argv: ["git", "diff", "--name-only", "-z", `${mainline.branch}...${branch}`],
						cwd: mainline.path,
					});
					if (diff.refused) return [];
					return diff.output
						.split("\0")
						.map((file) => file.trim())
						.filter(Boolean);
				}
			: undefined,
	};
	/** The tools a lead drives its own task with; installed once its assignment is bound to that task. */
	const installLeadTools = (agent: AgentSession, leadTaskId: string) => {
		const tools = createLeadOrchestratorTools({ ...toolHost, scopeTaskId: leadTaskId });
		for (const tool of tools) ensureChildTool(agent, tool.name, () => tool);
		// Creation configures the child before these exist, so activate them explicitly.
		agent.setActiveToolsByName([...new Set([...agent.getActiveToolNames(), ...tools.map((tool) => tool.name)])]);
	};
	const getWorkerTools = () =>
		[
			...new Set([
				// Children may open their own plain subagents; configureAgent registers their tool.
				"subagents",
				...workerTools,
				...root
					.getAllTools()
					.filter((tool) => tool.exposure === "codemode" || tool.exposure === "deferred")
					.map((tool) => tool.name),
			]),
		].filter((name) => !["tasks", "ask", "create_goal"].includes(name));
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
			healthFacts: () => supervisor?.facts() ?? [],
			resolveWorktree,
			resolvePlannerStep,
			host,
			root,
			settingsManager: root.settingsManager,
			getWorkerTools,
			resolveNotificationRecipient: (task) => {
				if (task.request.role === "lead") return root;
				const subtask = taskStore.subtaskByAssignment(task.id);
				if (!subtask) return root;
				try {
					const parentTask = taskStore.requireTask(subtask.taskId);
					if (!parentTask.leadAssignmentId) return root;
					const leadAssignment = scheduler?.inspect(parentTask.leadAssignmentId);
					if (!leadAssignment?.agentId) return root;
					if (["cancelled", "failed", "interrupted", "stalled"].includes(leadAssignment.status)) return root;
					return host.session(leadAssignment.agentId);
				} catch {
					return root;
				}
			},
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
				const ensureTool = (name: string, create: () => ToolDefinition) => ensureChildTool(agent, name, create);
				const identity = () => childIdentity(agent.sessionId);
				if (task.request.role !== "lead") {
					// A child reports about the subtask it runs; it is resolved from the session id, so the
					// bind does not depend on creation order.
					const owner = () => {
						const subtask = taskStore.subtaskByAgent(agent.sessionId);
						return subtask ? { subtaskId: subtask.id } : undefined;
					};
					ensureTool("orchestrator_report", () =>
						createOrchestratorReportTool({
							store: taskStore,
							resolveSubtaskId: () => owner()?.subtaskId,
							steer: steerAssignment,
							assignmentValidations,
							recordVerdict: (verdict) => {
								const assignmentId = taskStore.requireSubtask(verdict.subtaskId).assignmentId;
								if (!assignmentId) throw new Error("This subtask has no scheduler assignment to review");
								pendingVerdicts.set(assignmentId, { ...verdict });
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
					createPlannerPlanTool(
						planStore,
						identity,
						plannerPlanActions(task.request.role),
						task.request.role === "planner"
							? (plan) => {
									// Workers execute this task's steps; the path belongs on the task, not the lead.
									const subtask = taskStore.subtaskByAgent(agent.sessionId);
									if (subtask) taskStore.setTaskPlannerPath(subtask.taskId, plan.path);
								}
							: undefined,
					),
				);
				if (task.request.role === "scout" || task.request.role === "reviewer") {
					const workspace = agent.sessionManager.getCwd();
					ensureTool("child_exec", () => createChildExecTool(workspace));
					// Scouts and reviewers dispatch commands through child_exec, which runs slow commands
					// as background jobs; these let them read, list and stop those jobs.
					ensureTool("job_output", () => createToolDefinitionFromAgentTool(createJobOutputTool()));
					ensureTool("job_kill", () => createToolDefinitionFromAgentTool(createJobKillTool()));
					ensureTool("job_list", () => createToolDefinitionFromAgentTool(createJobListTool()));
				}
				if (task.request.role === "lead") {
					// The lead's task already lives in the global store, bound through leadAssignmentId.
					// createAssignment configures a fresh child before the creator knows the assignment id,
					// so a missing binding here means startTask will install the lead tools after binding.
					const leadTask = taskStore.taskByLeadAssignment(task.id);
					if (leadTask) installLeadTools(agent, leadTask.id);
				}
				ensureTool("validation", () => childValidationTool(agent.sessionId));
				const policy = getChildRolePolicy(task.request.role, getWorkerTools);
				// Only roles whose tool policy includes the plain subagent tool (workers today) get one:
				// its children are hosted under this session, never the root, so task worktree isolation
				// and the depth limit hold.
				if (policy.allowedToolNames.includes("subagents"))
					ensureTool("subagents", () => createSubagentTool(host, agent.sessionId));
				const tools = new Set(policy.allowedToolNames);
				const requiredTools = childHostTools(task.request.role);
				agent.addToolCallGuard((name) => {
					const activeTask = getScheduler().activeAttemptForAgent(agent.sessionId);
					if (!activeTask || getScheduler().getChildAttemptState(activeTask) !== "active_attempt")
						return "Child tool calls require an active task attempt bound to the current root navigation.";
					const expected = childToolDefinitions.get(agent.sessionId)?.get(name);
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
		/** Applied once a review attempt ends; the verdict recorded at its start moves the landing. */
		const applyPendingVerdict = (event: TaskSchedulerEvent) => {
			if (event.type !== "task") return;
			const pending = pendingVerdicts.get(event.task.id);
			if (!pending) return;
			if (event.task.status !== "completed") {
				// An interrupted attempt still holds its verdict for when it resumes; a dead one takes
				// it away, so the lead learns to arrange another review instead of waiting for nothing.
				if (event.task.status === "failed" || event.task.status === "cancelled") {
					pendingVerdicts.delete(event.task.id);
					try {
						const subtask = taskStore.requireSubtask(pending.subtaskId);
						const task = taskStore.requireTask(subtask.taskId);
						if (task.leadAssignmentId)
							void getScheduler()
								.sendAssignment(
									task.leadAssignmentId,
									`复查未能完成（${event.task.status}）。请重新安排审查，或重新请求交付。`,
								)
								.catch(() => undefined);
					} catch {
						// The subtask or task is gone; the leaked entry is what this consumed.
					}
				}
				return;
			}
			pendingVerdicts.delete(event.task.id);
			try {
				// A report carries its validation inside the evidence objects; the scheduler's
				// recorded-call check reads the top-level id, so pass the last cited call.
				let evidenceCallId: string | undefined;
				for (let i = pending.evidence.length - 1; i >= 0; i -= 1) {
					const item = pending.evidence[i];
					if (item.validationCallId) {
						evidenceCallId = item.validationCallId;
						break;
					}
				}
				scheduler!.recordReviewOutcome(
					event.task.id,
					pending.verdict,
					pending.scope,
					pending.evidence,
					pending.notRun,
					evidenceCallId,
				);
				// A passing review of a rebased branch is exactly what the landing gate waits for.
				if (pending.verdict === "passed") {
					const reviewed = taskStore.requireSubtask(pending.subtaskId);
					for (const landing of taskStore.listLandings()) {
						if (landing.taskId !== reviewed.taskId || landing.state !== "rebased") continue;
						taskStore.updateLanding(landing.id, { state: "checked", checkedAt: Date.now() });
						// The second gate raises itself: a re-checked branch waits for the user's land.
						taskStore.addPending({
							taskId: reviewed.taskId,
							category: "acceptance",
							kind: "landing_land",
							landingId: landing.id,
							question: `复查已通过：任务「${taskStore.requireTask(reviewed.taskId).title}」的分支（landing ${landing.id}）可以合并进主线。批准？`,
							options: [
								{ id: "o1", label: "批准", effect: "快进合入主线，任务完成" },
								{ id: "o2", label: "修改", effect: "退回 lead，按你的回答修改后重新请求" },
							],
							blocking: "task",
							blocksWhat: ["合入主线"],
						});
					}
				}
			} catch (error) {
				// A verdict that cannot be recorded is a decision for the user, not a silent drop.
				let subtaskTaskId: string | undefined;
				try {
					subtaskTaskId = taskStore.requireSubtask(pending.subtaskId).taskId;
				} catch {
					// The subtask vanished; the decision waits unscoped at the window's top.
				}
				const message = `Review verdict could not be recorded: ${error instanceof Error ? error.message : String(error)}`;
				try {
					taskStore.addPending({
						...(subtaskTaskId ? { taskId: subtaskTaskId } : {}),
						category: "acceptance",
						question: message,
						options: [],
						blocking: "task",
					});
				} catch {
					// The task already waits on the user; its lead hears it instead.
					const lead = subtaskTaskId ? taskStore.requireTask(subtaskTaskId).leadAssignmentId : undefined;
					if (lead) void steerAssignment(lead, message).catch(() => undefined);
				}
			}
		};
		scheduler.subscribe((event) => {
			// Scheduler statuses end in the store: every finished or interrupted assignment updates
			// the subtask that assignment runs, whatever the role.
			if (event.type === "task") dispatcher.finish(event.task);
			applyPendingVerdict(event);
		});
		/** Tier-3 watchdog notices: the human hears these; the UI subscribes. */
		const noticeListeners = new Set<(notice: { taskId?: string; text: string }) => void>();
		// The supervisor watches the same stream and reports facts: a dead attempt reruns, a silent
		// one becomes one fact for the root, and an anomaly left unhandled twice reaches the human.
		supervisor = createSupervisor({
			store: taskStore,
			scheduler: () => getScheduler(),
			notifyRoot: (content) =>
				root.sendCustomMessage(
					{ customType: "vanora.orchestrator.health-fact", content, display: false },
					{ triggerTurn: true, deliverAs: "followUp" },
				),
			notifyHuman: (notice) => {
				for (const listener of noticeListeners) listener(notice);
			},
			rerunSubtask: (subtaskId, reason) => dispatcher.rerun(subtaskId, reason),
			...(worktreeManager
				? {
						listWorktrees: async () =>
							(await worktreeManager.list()).map(({ id, name, path }) => ({ id, name, path })),
					}
				: {}),
		});
		/** Set once the worktree branch runs; landing needs a worktree manager. */
		let mergeQueue: MergeQueue | undefined;
		/** Amended tasks whose worktree branches from their predecessor's branch HEAD. */
		const baseTaskOf = new Map<string, string>();
		/**
		 * Start a task: give it its worktree (once; a restarted task keeps it) and lead, dispatch the
		 * lead, and move it to drafting. A failure leaves the worktree for the user to delete.
		 */
		const startTask = async (taskId: string) => {
			const task = taskStore.requireTask(taskId);
			let worktreeId = task.worktreeId;
			if (!worktreeId) {
				if (worktreeManager) {
					const baseTask = baseTaskOf.get(task.id);
					const baseWorktree = baseTask ? taskStore.requireTask(baseTask).worktreeId : undefined;
					const baseRef = baseWorktree ? await worktreeManager.headCommit(baseWorktree) : undefined;
					worktreeId = (await worktreeManager.create({ name: task.title, ...(baseRef ? { baseRef } : {}) })).id;
					await worktreeManager.refreshNames();
				} else worktreeId = "root";
				taskStore.setTaskWorktree(task.id, worktreeId);
				baseTaskOf.delete(task.id);
			}
			const assignment = await getScheduler().createAssignment({
				role: "lead",
				task: task.title,
				title: task.title,
				worktreeId,
				...(task.context ? { context: task.context } : {}),
				...(task.scoutFindings ? { scoutFindings: task.scoutFindings } : {}),
				assignmentPacket: { role: "lead", objective: task.title },
			});
			taskStore.setTaskLeadAssignment(task.id, assignment.id);
			if (!assignment.agentId) throw new Error(`Lead assignment ${assignment.id} has no child agent`);
			installLeadTools(getScheduler().host.session(assignment.agentId), task.id);
			await getScheduler().sendAssignment(assignment.id);
			if (taskStore.requireTask(task.id).phase === "queued") taskStore.moveTask(task.id, "drafting");
			return { taskId: task.id, worktreeId, assignmentId: assignment.id };
		};

		/**
		 * One slot is free: the queue's head starts, whether a task just closed or the session restarted.
		 * A queued task with a lead already has its expectation confirmed and moves straight to `ready`
		 * while its lead is woken; a legacy queued task without a lead starts its lead in `drafting`.
		 * Dequeues are serialized so two closes in one batch start two distinct heads, never the same one.
		 */
		let dequeue: Promise<unknown> = Promise.resolve();
		const startNextQueued = () => {
			const run = dequeue.then(async () => {
				if (inFlight(taskStore.allTasks()).length >= TASK_LIMIT) return undefined;
				const head = taskStore.nextQueued();
				if (!head) return undefined;
				if (head.leadAssignmentId) {
					taskStore.moveTask(head.id, "ready");
					await getScheduler().sendAssignment(
						head.leadAssignmentId,
						"并发槽位已释放，任务进入 ready。用 orchestrator_subtask_create 派 planner 或 worker 开始执行。",
					);
					return {
						taskId: head.id,
						worktreeId: head.worktreeId ?? "root",
						assignmentId: head.leadAssignmentId,
					};
				}
				return startTask(head.id);
			});
			dequeue = run.then(
				() => undefined,
				() => undefined,
			);
			return run;
		};

		/** The anchor a re-check reviews: the task's latest reviewable (worker or planner) subtask gives the packet. */
		const dispatchLandingRecheck = async (landing: Landing) => {
			const task = taskStore.requireTask(landing.taskId);
			const anchor = taskStore
				.subtasksOf(landing.taskId)
				.reverse()
				.find((subtask) => subtask.assignmentId && (subtask.role === "worker" || subtask.role === "planner"));
			if (!anchor?.assignmentId)
				throw new Error(`Landing ${landing.id} has no dispatched worker or planner subtask to review against`);
			return dispatcher.dispatch({
				taskId: landing.taskId,
				role: "reviewer",
				task: `复查 landing ${landing.id}：分支已 rebase 到主线，重新检查「${task.title}」的实现`,
				...(landing.worktreeId ? { worktreeId: landing.worktreeId } : {}),
				ref: anchor.id,
				packet: buildPacket({
					role: "reviewer",
					ref: anchor.assignmentId,
					objective: `重新检查 rebase 后的「${task.title}」，只核改动部分`,
				}),
			});
		};

		/** The first gate confirmed: admit the branch, rebase it onto the mainline, then re-check. */
		const admitLanding = async (landingId: string) => {
			if (!mergeQueue) throw new Error("Admitting a branch needs worktrees");
			const landing = taskStore.requireLanding(landingId);
			const task = taskStore.requireTask(landing.taskId);
			await mergeQueue.request(landingId);
			try {
				await mergeQueue.rebase(landingId);
			} catch (error) {
				// A conflict sends the branch back to work: the landing retreats past the first gate,
				// so the next cycle re-raises "landing_request" instead of reusing the stale approval.
				taskStore.updateLanding(landingId, { state: "checked", checkedAt: 0, requestedAt: 0 });
				if (taskStore.requireTask(landing.taskId).phase === "integrating")
					taskStore.moveTask(landing.taskId, "active");
				const message = error instanceof Error ? error.message : String(error);
				// Only the lead knows which worker can resolve this; an unscheduled packetless dispatch
				// would be rejected outright, so the conflict resolution is the lead's to arrange.
				if (task.leadAssignmentId)
					await getScheduler().sendAssignment(
						task.leadAssignmentId,
						`用户批准纳入合并，但 rebase 冲突：landing 已回退。请自行安排 worker 解决冲突（${message}），解决后重新请求交付。`,
					);
				return;
			}
			await dispatchLandingRecheck(landing);
		};

		/** The second gate confirmed: land the checked branch, then complete and dequeue the queue. */
		const landLanding = async (landingId: string) => {
			if (!mergeQueue) throw new Error("Landing a branch needs worktrees");
			const task = taskStore.requireTask(taskStore.requireLanding(landingId).taskId);
			let landed: Awaited<ReturnType<typeof mergeQueue.land>>;
			try {
				landed = await mergeQueue.land(landingId);
			} catch (error) {
				// A retreat inside the queue still leaves this answer consumed: without telling the
				// lead, guide and user would wait on a landing that silently went back one gate.
				const landing = taskStore.requireLanding(landingId);
				if (landing.state !== "merging" && landing.state !== "merged") {
					if (task.leadAssignmentId)
						await getScheduler().sendAssignment(
							task.leadAssignmentId,
							`用户批准合并，但落地失败：${error instanceof Error ? error.message : String(error)}。landing 已回退，请在修复后重新请求交付走完两道闸门。`,
						);
					if (taskStore.requireTask(task.id).phase === "integrating") taskStore.moveTask(task.id, "active");
					return;
				}
				throw error;
			}
			const entry = taskStore.completeIfReady(task.id);
			if (!task.leadAssignmentId) return;
			await getScheduler().sendAssignment(
				task.leadAssignmentId,
				`用户批准合并：landing ${landingId} 已落主线（${landed.commit}）。${
					entry ? "任务完成，请收尾。" : "任务还有未完成项或未落地的分支，请继续。"
				}`,
			);
			// Task done: stop the lead and let the next queued task in; the worktree stays.
			if (entry) await deleteHost.onTaskClosed?.(task.id);
		};

		const deleteHost: DeleteNodeHost & {
			onTaskClosed?: (taskId: string) => Promise<void>;
		} = {
			store: taskStore,
			// Only the lead's session stops; its worktree survives for review and landing.
			onTaskClosed: async (taskId) => {
				const assignmentId = taskStore.requireTask(taskId).leadAssignmentId;
				if (
					assignmentId &&
					getScheduler()
						.list()
						.some((assignment) => assignment.id === assignmentId)
				) {
					await getScheduler().cancel(assignmentId);
				}
				await startNextQueued();
			},
			stopSubtask: async (subtaskId) => {
				await dispatcher.stop(subtaskId).catch(() => undefined);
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
		};
		releaseTaskSlot = (taskId) =>
			taskId ? (deleteHost.onTaskClosed?.(taskId) ?? Promise.resolve()) : startNextQueued().then(() => undefined);
		const rootTools = createRootOrchestratorTools({
			...toolHost,
			...deleteHost,
			healthFacts: () => supervisor?.facts() ?? [],
			// A task owns one worktree and one lead; the lead then dispatches everything inside it.
			createTask: async (input) => {
				const request = taskStore.requestByText(input.request);
				const task = taskStore.addTask({
					requestId: request.id,
					title: input.title.slice(0, 120),
					...(input.priority !== undefined ? { priority: input.priority } : {}),
					...(input.context?.length ? { context: input.context } : {}),
					...(input.scoutFindings?.length ? { scoutFindings: input.scoutFindings } : {}),
					...(input.parentTaskId ? { parentTaskId: input.parentTaskId } : {}),
				});
				if (input.baseTaskId) baseTaskOf.set(task.id, input.baseTaskId);
				// Over the in-flight limit the task keeps its queue place; it starts when a slot frees.
				if (task.phase === "queued") return { taskId: task.id };
				return startTask(task.id);
			},
			// Root-only: a standalone scout is not attached to a task and does not take a slot.
			scout: async (input) => {
				const assignment = await getScheduler().createAssignment({
					role: "scout",
					task: input.task,
					...(input.packet !== undefined
						? { assignmentPacket: input.packet as TaskRequest["assignmentPacket"] }
						: {}),
				});
				const sent = await getScheduler().sendAssignment(assignment.id);
				return { assignmentId: sent.id, state: sent.status };
			},
		});
		for (const tool of rootTools) root.registerCustomTool(tool);
		// The root's own plain subagent tool: role routing and task worktree assignment stay in
		// the scheduler; this only hosts ordinary child agents on the root conversation.
		root.registerCustomTool(createSubagentTool(host, root.sessionId));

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
				worktrees: worktreeManager,
				mainlineId: "root",
				...(root.settingsManager.getSettings().validation?.fullCheck?.length
					? { fullCheck: root.settingsManager.getSettings().validation!.fullCheck }
					: {}),
				run: async (argv, cwd) => {
					const result = await runChildExec({ argv, cwd });
					return { exitCode: result.exitCode, output: result.refused ?? result.output };
				},
				cwdOf: async (id) => (await worktreeManager.resolveWorktree(id))?.cwd ?? root.sessionManager.getCwd(),
			});
			worktrees = createWorktreeControlSurface(worktreeManager, {
				isWorktreeInUse: (id) => getScheduler().isWorktreeInUse(id),
			});
			root.registerCustomTool(createWorktreeTool(worktrees));
		}
		refreshTools();
		await scheduler.restore();
		// A restart leaves the queue running: keep starting heads while slots are free.
		while (await startNextQueued()) {}
		return {
			scheduler,
			deleteNode: (target) => deleteNode(deleteHost, target),
			worktreeName: (id) => (id === "root" ? "root" : worktreeManager?.cachedName(id)),
			refreshWorktreeNames: async () => {
				await worktreeManager?.refreshNames();
			},
			subtaskForAssignment: (assignmentId) => dispatcher.subtaskFor(assignmentId),
			// One row per unfinished task; the payload keys on what the lead, not its children, reports.
			taskStates: () =>
				taskStore.unfinishedTasks().map((task) => {
					let leadInterrupted = false;
					let leadWorking = false;
					if (task.leadAssignmentId) {
						try {
							const status = getScheduler().inspect(task.leadAssignmentId).status;
							leadInterrupted = status === "interrupted";
							leadWorking = status === "running" || status === "queued" || status === "created";
						} catch {
							// The scheduler forgets assignments pruned from the visible tree.
						}
					}
					return {
						taskId: task.id,
						title: task.title,
						phase: task.phase,
						expectationFrozen: task.frozenAt !== 0,
						done: task.doneResults?.filter((entry) => entry.passed).length ?? 0,
						total: task.expectation?.done.length ?? 0,
						leadInterrupted,
						working:
							leadWorking ||
							taskStore
								.subtasksOf(task.id)
								.some((subtask) => subtask.state === "running" || subtask.state === "queued"),
					};
				}),
			pendingItems: () => taskStore.openPending().map((item) => ({ ownerId: root.sessionId, item })),
			answeredPending: (taskId) => taskStore.answeredPending(taskId),
			healthFacts: () => supervisor?.facts() ?? [],
			subscribeNotices: (listener) => {
				noticeListeners.add(listener);
				return () => {
					noticeListeners.delete(listener);
				};
			},
			pendingDecisions: () => taskStore.openPending().length,
			answerPending: async (pendingId, answer) => {
				const item = taskStore.openPending().find((candidate) => candidate.id === pendingId);
				if (!item) throw new Error(`Unknown pending decision: ${pendingId}`);
				taskStore.answerPending(pendingId, answer);
				// The expectations' answer is the freezing gate: a confirmation freezes the task, and
				// anything else goes back to the lead as an amendment request.
				if (item.kind === "expectation" && item.taskId) {
					const task = taskStore.requireTask(item.taskId);
					if (!task.leadAssignmentId) return;
					if (CONFIRM_ANSWERS.has(answer.trim().toLowerCase())) {
						const frozen = taskStore.freezeExpectation(item.taskId);
						await getScheduler().sendAssignment(
							task.leadAssignmentId,
							frozen.phase === "queued"
								? "用户确认了预期并已冻结；当前 5 个并发执行槽位已满，任务已进入队列，槽位释放后会自动通知你开始执行。"
								: "用户确认了预期并已冻结，预期从此不可改。用 orchestrator_subtask_create 派 planner 或 worker 开始执行。",
						);
						return;
					}
					await getScheduler().sendAssignment(
						task.leadAssignmentId,
						`用户没有确认预期，回答是：「${answer}」。请据此修改预期并再次提交。`,
					);
					return;
				}
				// The delivery's answer is the exit gate: approving records every item as passed,
				// registers the branch as one landing, and moves the task to integrating. Anything
				// else goes back to the lead as a change request.
				if (item.kind === "delivery" && item.taskId) {
					const task = taskStore.requireTask(item.taskId);
					if (!task.leadAssignmentId) return;
					const trimmedAnswer = answer.trim();
					const chosen = item.options.find(
						(option) =>
							option.label.startsWith("批准：") &&
							(trimmedAnswer === option.label || trimmedAnswer === option.label.slice("批准：".length).trim()),
					);
					const chosenCandidate = chosen ? chosen.label.slice("批准：".length).trim() : undefined;
					const chosenText = chosen
						? `（选用方案：「${chosenCandidate}」${chosen.branch ? `，分支 ${chosen.branch}` : ""}）`
						: "";
					if (CONFIRM_ANSWERS.has(trimmedAnswer.toLowerCase()) || chosenCandidate !== undefined) {
						const total = task.expectation?.done.length ?? 0;
						for (let index = 0; index < total; index++) {
							taskStore.recordDoneResult(
								item.taskId,
								index,
								true,
								chosenCandidate ? `选用方案：${chosenCandidate}` : undefined,
							);
						}
						let current = taskStore.requireTask(item.taskId);
						if (current.phase === "ready") current = taskStore.moveTask(item.taskId, "active");
						// One branch, one landing: a re-delivery re-checks the branch it already has
						// instead of registering a second landing that can never merge.
						const existing = taskStore
							.listLandings()
							.find((landing) => landing.taskId === item.taskId && landing.state !== "merged");
						const landing =
							existing ?? taskStore.addLanding({ taskId: item.taskId, worktreeId: task.worktreeId ?? "root" });
						taskStore.updateLanding(landing.id, { state: "checked", checkedAt: Date.now() });
						await getScheduler().sendAssignment(
							task.leadAssignmentId,
							`用户批准了交付${chosenText}：验收结论已记录，分支已作为 landing 登记（checked）。${chosen?.branch ? "请把所选方案的分支内容落到任务分支后再走合入。" : ""}合并走两道人工闸门。`,
						);
						return;
					}
					await getScheduler().sendAssignment(
						task.leadAssignmentId,
						`用户没有批准交付，回答是：「${answer}」。请修改工作后再次请求交付。`,
					);
					return;
				}
				// The merge gates are the user's: the first admits the branch to the flow, the second
				// lands it. Anything else goes back to the lead as a change request.
				if ((item.kind === "landing_request" || item.kind === "landing_land") && item.landingId) {
					if (!CONFIRM_ANSWERS.has(answer.trim().toLowerCase())) {
						const landing = taskStore.requireLanding(item.landingId);
						const task = taskStore.requireTask(landing.taskId);
						if (task.leadAssignmentId)
							await getScheduler().sendAssignment(
								task.leadAssignmentId,
								`用户没有批准合并，回答是：「${answer}」。请修改后重新请求。`,
							);
						return;
					}
					if (item.kind === "landing_land") await landLanding(item.landingId);
					else await admitLanding(item.landingId);
					return;
				}
				// No task scopes it: the arbitration happens in the root conversation itself.
				if (!item.taskId) {
					await root.sendCustomMessage(
						{
							customType: "vanora.orchestrator.pending-decision",
							content: `用户裁决「${item.question}」：${answer}`,
							display: false,
						},
						{ triggerTurn: true, deliverAs: "followUp" },
					);
					return;
				}
				const task = taskStore.requireTask(item.taskId);
				if (!task.leadAssignmentId) return;
				await getScheduler().sendAssignment(task.leadAssignmentId, `Decision on "${item.question}": ${answer}`);
			},
			taskTrees: () => {
				return taskStore.allTasks().map((task) => {
					const subtasks = taskStore.subtasksOf(task.id);
					// One worktree per task: every subtask works in the task's worktree.
					const worktreeId = task.worktreeId ?? subtasks[0]?.worktreeId ?? "root";
					const worktreeName = worktreeId === "root" ? "root" : worktreeManager?.cachedName(worktreeId);
					const settled = task.phase === "done" || task.phase === "abandoned";
					return {
						taskId: task.id,
						...(task.leadAssignmentId ? { leadAssignmentId: task.leadAssignmentId } : {}),
						title: task.title,
						phase: task.phase,
						done: subtasks.filter((subtask) => subtask.state === "succeeded").length,
						total: subtasks.length,
						startedAt: task.frozenAt > 0 ? task.frozenAt : task.createdAt,
						// A settled task's end is its settle stamp unless a later delivery result says otherwise.
						...(settled
							? {
									endedAt:
										Math.max(task.settledAt ?? 0, ...(task.doneResults ?? []).map((result) => result.at)) ||
										undefined,
								}
							: {}),
						worktrees: [
							{
								worktreeId,
								...(worktreeName ? { worktreeName } : {}),
								subtasks: subtasks.map((subtask) => ({
									id: subtask.id,
									role: subtask.role,
									state: subtask.state,
									...(subtask.assignmentId ? { assignmentId: subtask.assignmentId } : {}),
									attempt: subtask.attempt,
									...(subtask.ref ? { ref: subtask.ref } : {}),
								})),
							},
						],
					};
				});
			},
			...(worktrees ? { worktrees } : {}),
			refreshTools,
			async dispose() {
				removeRootToolGuard();
				supervisor?.dispose();
				await getScheduler().dispose();
			},
		};
	} catch (error) {
		removeRootToolGuard();
		supervisor?.dispose();
		if (scheduler) await scheduler.dispose();
		else await host.dispose();
		throw error;
	}
}
