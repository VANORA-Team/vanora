import { realpath } from "node:fs/promises";
import { Type } from "typebox";
import { Value } from "typebox/value";
import { CONFIG_DIR_NAME, getAgentDir } from "../config.ts";
import type { AgentRole } from "./agent-roles.ts";
import type { AgentSession } from "./agent-session.ts";
import { runChildExec } from "./child-exec.ts";
import { type DeleteNodeHost, type DeleteResult, type DeleteTarget, deleteNode } from "./delete-node.ts";
import type { ToolDefinition } from "./extensions/types.ts";
import { type GitGuardScope, shellToolGuard } from "./git-guard.ts";
import { commitTaskWork, settleWorkerSubtask } from "./harness-commit.ts";
import { createToolNameMatcher } from "./mcp-servers.ts";
import { createMergeQueue, type MergeQueue, type RebaseOutcome, raiseLandingApproval } from "./merge-queue.ts";
import { PlannerPlanStore, plannerPlanActions } from "./planner-plan.ts";
import { createSchedulerGateway } from "./scheduler-gateway.ts";
import { ScoutFindingsStore, scoutFindingActions } from "./scout-findings.ts";
import { type CreateSessionHostOptions, createSessionHost } from "./session-host-sdk.ts";
import { HOST_CHILD_DELETED } from "./session-host-state.ts";
import { applyToolModifiers, isToolModifier, SettingsManager } from "./settings-manager.ts";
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
import { CONFIRM_ANSWERS, inFlight, type Landing, type PendingItem, type Subtask, TASK_LIMIT } from "./task-tree.ts";
import { createAgentMessageTool } from "./tools/agent-message.ts";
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
import {
	CAPTURE_BLOCKS,
	type CaptureMode,
	captureFromAnswer,
	excludeFromGit,
	findRepoRoot,
	removeScratch,
	suggestCapture,
	writeVisualDraft,
} from "./ui-capture.ts";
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

/**
 * The git guard's scope for an assignment's worktree: full freedom on the primary worktree
 * (the mainline's home needs no guard), the task worktree's branch inside a managed one.
 */
function gitScopeOf(worktreeId: string | undefined, branch: string | undefined): GitGuardScope | undefined {
	if (worktreeId === undefined || worktreeId === "root") return undefined;
	return { ownWorktree: true, ...(branch ? { ownBranch: branch } : {}) };
}

function childHostTools(role: AgentRole): string[] {
	return [
		"orchestrator_report",
		"findings",
		"planner_plan",
		// Peer messaging between the agents under this root; installed by configureAgent for every role.
		"agent_message",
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
			/** What the subtask is for, from its assignment request; long text is cut. */
			objective?: string;
		}[];
	}[];
}

export interface Orchestrator {
	scheduler: TaskScheduler;
	/** Delete a task, a worktree or a sub agent; the same rules the command tool enforces. */
	deleteNode(target: DeleteTarget): Promise<DeleteResult>;
	/** Child sessions the user deleted; their assignments stay on record but no longer list as agents. */
	deletedAgents(): ReadonlySet<string>;
	/** Every task tree the orchestrator owns, root and lead alike; cancelled (abandoned) tasks are excluded. */
	taskTrees?(): TaskTreeSnapshot[];
	/** Tasks the user cancelled, restorable through orchestrator_task_resume. */
	abandonedTasks?(): { taskId: string; title: string; settledAt?: number }[];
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
	/** The watchdog raised or withdrew a pending item outside any session event; refresh the window. */
	subscribePendingChanges?(listener: () => void): () => void;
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
	/** The repository root: AGENTS.md and manifests are read here, and drafts live under its `.vanora/scratch/`. */
	const projectRoot = await findRepoRoot(root.sessionManager.getCwd());
	/**
	 * The capture declaration is project settings bound to the repository root, not to wherever the
	 * session started: from a subdirectory the root's own `.vanora/settings.json` is read and written.
	 */
	const sessionProjectDir = root.settingsManager.getProjectResourceRoot() ?? root.sessionManager.getCwd();
	const captureSettings =
		(await realpath(sessionProjectDir).catch(() => sessionProjectDir)) ===
		(await realpath(projectRoot).catch(() => projectRoot))
			? root.settingsManager
			: SettingsManager.create(projectRoot, options.agentDir ?? getAgentDir(), {
					projectTrusted: root.settingsManager.isProjectTrusted(),
				});
	/** A capture the user confirmed this session when project settings could not be written. */
	let sessionCapture: { mode: CaptureMode } | undefined;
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
			/** The attempt the reviewer reported on; a continued attempt invalidates the verdict. */
			attempt: number;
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
	/**
	 * Upper feedback steers a running agent. A lead that is not running is continued, because it is
	 * the one that must act; any other agent keeps the note in its inbox for its next turn.
	 */
	const steerAssignment = async (assignmentId: string, text: string) => {
		const lead = getScheduler().inspect(assignmentId).request.role === "lead";
		await getScheduler().sendAssignment(assignmentId, text, { kind: "feedback", continueIdle: lead });
	};
	const assignmentValidations = (assignmentId: string) => {
		try {
			return getScheduler().inspect(assignmentId).validations ?? [];
		} catch {
			return [];
		}
	};
	/** The subtask's one-line objective, taken from its scheduler assignment request. */
	const objectiveOf = (subtaskId: string): string | undefined => {
		const assignmentId = taskStore.requireSubtask(subtaskId).assignmentId;
		if (!assignmentId) return undefined;
		try {
			const request = getScheduler().inspect(assignmentId).request;
			return request.title ?? request.task;
		} catch {
			return undefined;
		}
	};
	/** The one-liner shown beside a subtask id; a long objective is cut for display. */
	const oneLiner = (text: string | undefined) =>
		text ? (text.length > 120 ? `${text.slice(0, 119)}…` : text) : undefined;
	/** Wait for the given assignments' runs to end (stopping their agents when still marked running),
	 * then commit what they left in the task's worktree on the task branch. */
	const commitAfterRunsStop = async (
		taskId: string,
		reason: string,
		assignments: readonly string[],
		agents: readonly string[],
	) => {
		await Promise.all([
			...agents.map((agentId) =>
				getScheduler()
					.host.stop(agentId)
					.catch(() => undefined),
			),
			...assignments.map((assignmentId) => getScheduler().whenSettled(assignmentId)),
		]);
		if (!worktreeManager) return [];
		return commitTaskWork({ store: taskStore, worktrees: worktreeManager, taskId, reason });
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
			await getScheduler().sendAssignment(task.leadAssignmentId, input.message, { continueIdle: true });
			return { phase: taskStore.requireTask(task.id).phase };
		},
		steer: steerAssignment,
		assignmentValidations,
		subtaskObjective: objectiveOf,
		// Delivery discloses what the task's agents were told but never read; a finished background
		// job's result is not a message and stays out of the summary.
		unreadMessages: (taskId) => {
			const task = taskStore.requireTask(taskId);
			const recipients = new Map<string, string>();
			if (task.leadAssignmentId) recipients.set(task.leadAssignmentId, "lead");
			for (const subtask of taskStore.subtasksOf(taskId))
				if (subtask.assignmentId) recipients.set(subtask.assignmentId, subtask.id);
			return getScheduler()
				.unreadMessages([...recipients.keys()])
				.filter(({ entry }) => entry.kind !== "job")
				.map(({ assignmentId, entry }) => ({
					recipient: recipients.get(assignmentId) ?? assignmentId,
					kind: entry.kind,
					text: entry.text,
					deliveredAt: entry.deliveredAt,
					possiblyStale: entry.possiblyStale === true,
				}));
		},
		onTaskClosed: (taskId) => releaseTaskSlot?.(taskId) ?? Promise.resolve(),
		onSlotReleased: () => releaseTaskSlot?.("") ?? Promise.resolve(),
		// The delivery summary diffs the task branch's HEAD commit against the mainline commit it sits
		// on: the base its landing recorded at the last rebase, else where it forked from the mainline.
		deliverChangedFiles: worktreeManager
			? async (taskId) => {
					const task = taskStore.requireTask(taskId);
					const worktreeId = task.worktreeId;
					if (!worktreeId || worktreeId === "root") return [];
					const landed = taskStore
						.listLandings()
						.findLast((landing) => landing.taskId === taskId && landing.baseSha);
					const base = landed?.baseSha ?? (await worktreeManager.mergeBase("root", worktreeId));
					return worktreeManager.diffFiles(worktreeId, base);
				}
			: undefined,
		captureDeclaration: () => captureSettings.getOrchestrationCapture() ?? sessionCapture,
		suggestCapture: () => suggestCapture(projectRoot),
		writeVisualDraft: (taskId, index, visual) =>
			writeVisualDraft({
				repoRoot: projectRoot,
				sessionId: root.sessionId,
				taskId,
				index,
				form: visual.form,
				draft: visual.draft,
			}),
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
	const refreshTools = () => {
		// The root keeps its own working tools (bash, read, edit, ...): the mainline must stay
		// able to handle part of its work itself. Non-orchestrator tool names are only harvested
		// here so children inherit the root's toolset.
		for (const name of root.getActiveToolNames()) if (!isOrchestratorTool(name)) workerTools.add(name);
		const next = JSON.stringify([...workerTools].sort());
		if (next !== recordedTools) {
			root.sessionManager.appendCustomEntry(WORKER_TOOLS_ENTRY, { tools: [...workerTools] });
			recordedTools = next;
		}
	};
	try {
		scheduler = new TaskScheduler({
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
					// bind does not depend on creation order. The assignment id is a fallback for sessions
					// whose agent binding has not landed yet (subtasks link the assignment before dispatch).
					const owner = () => {
						const subtask = taskStore.subtaskByAgent(agent.sessionId) ?? taskStore.subtaskByAssignment(task.id);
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
								pendingVerdicts.set(assignmentId, {
									...verdict,
									// Stamped now, not at configure time: a resumed reviewer re-reports on its
									// fresh attempt, and only the attempt the verdict was given on may apply.
									attempt: getScheduler().inspect(assignmentId).attempt,
								});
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
					// A command that wrote anyway is reverted by child_exec and persisted on the subtask;
					// while a worker of this worktree runs, its files are left alone and only recorded.
					ensureTool("child_exec", () =>
						createChildExecTool(workspace, {
							onViolation: (violation) => {
								const subtask = taskStore.subtaskByAgent(agent.sessionId);
								if (subtask) taskStore.recordReadOnlyViolation(subtask.id, violation);
							},
							writerLive: () =>
								getScheduler()
									.list()
									.some(
										(assignment) =>
											assignment.request.role === "worker" &&
											assignment.status === "running" &&
											assignment.worktreeId === task.worktreeId,
									),
						}),
					);
					// Scouts and reviewers dispatch commands through child_exec, which runs slow commands
					// as background jobs; these let them read, list and stop those jobs.
					ensureTool("job_output", () => createToolDefinitionFromAgentTool(createJobOutputTool(agent.sessionId)));
					ensureTool("job_kill", () => createToolDefinitionFromAgentTool(createJobKillTool(agent.sessionId)));
					ensureTool("job_list", () => createToolDefinitionFromAgentTool(createJobListTool(agent.sessionId)));
				}
				if (task.request.role === "lead") {
					// The lead's task already lives in the global store, bound through leadAssignmentId.
					// createAssignment configures a fresh child before the creator knows the assignment id,
					// so a missing binding here means startTask will install the lead tools after binding.
					const leadTask = taskStore.taskByLeadAssignment(task.id);
					if (leadTask) installLeadTools(agent, leadTask.id);
				}
				ensureTool("validation", () => childValidationTool(agent.sessionId));
				// `to` is a subtaskId; a lead may reach any subtask under this root, others stay in their task.
				ensureTool("agent_message", () =>
					createAgentMessageTool(async ({ to, text, messageId }) => {
						const recipient = taskStore.requireSubtask(to);
						if (
							task.request.role !== "lead" &&
							recipient.taskId !== taskStore.subtaskByAgent(agent.sessionId)?.taskId
						)
							throw new Error(`Subtask ${to} belongs to another task; peer messages stay inside one task`);
						if (!recipient.agentId) throw new Error(`Subtask ${to} has no agent yet`);
						const sent = await getScheduler().message(agent.sessionId, recipient.agentId, text, {
							...(messageId ? { messageId } : {}),
						});
						return {
							to,
							messageId: sent.id,
							...(sent.seq ? { seq: sent.seq } : {}),
							...(sent.duplicate ? { duplicate: true as const } : {}),
						};
					}),
				);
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
				// Every child with a shell (workers keep bash) runs under the irreversible-git guard, but
				// only when its work sits in a managed task worktree: there the tree's state changes —
				// commit, rebase, merge — are the subtask's normal work, and only work that crosses the
				// tree's boundary is refused. On the primary worktree (the mainline) no guard runs.
				agent.addToolCallGuard((name, args) => {
					const activeTask = getScheduler().activeAttemptForAgent(agent.sessionId);
					if (!activeTask) return undefined; // the tool guard above already refuses every call
					const branch =
						activeTask.branch ??
						(activeTask.worktreeId ? worktreeManager?.cachedBranch(activeTask.worktreeId) : undefined);
					const scope: GitGuardScope | undefined = gitScopeOf(activeTask.worktreeId, branch);
					return scope ? shellToolGuard(name, args, scope) : undefined;
				});
				agent.setActiveToolsByName(
					[...new Set([...agent.getActiveToolNames(), ...requiredTools])].filter(
						(name) => tools.has(name) && agent.getAllTools().some((tool) => tool.name === name),
					),
				);
			},
		});
		// A plain subagent an orchestration child opens (a worker's `subagents` tool), however deep
		// it nests and also when it is reopened after a restart, runs under its owning ancestor's
		// git scope, resolved per call so a scope never outlives the assignment that earned it.
		host.configureChildren((child, parentId) => {
			const ancestors: string[] = [];
			for (let cursor: string | undefined = parentId; cursor !== undefined; cursor = host.inspect(cursor).parentId)
				ancestors.push(cursor);
			child.addToolCallGuard((name, args) => {
				const byAgent = new Map(
					getScheduler()
						.list()
						.flatMap((assignment) => (assignment.agentId ? [[assignment.agentId, assignment] as const] : [])),
				);
				for (const cursor of ancestors) {
					const assignment = byAgent.get(cursor);
					if (!assignment) continue;
					const branch =
						assignment.branch ??
						(assignment.worktreeId ? worktreeManager?.cachedBranch(assignment.worktreeId) : undefined);
					const scope: GitGuardScope | undefined = gitScopeOf(assignment.worktreeId, branch);
					return scope ? shellToolGuard(name, args, scope) : undefined;
				}
				// No owning assignment: an ordinary subagent, under no git guard.
				return undefined;
			});
		});
		/** Remember the branch head a finished check described, so an unchanged re-delivery reuses it. */
		const stampLandingHead = async (landingId: string): Promise<void> => {
			if (!worktreeManager) return;
			const landing = taskStore.requireLanding(landingId);
			const head = await worktreeManager.headCommit(landing.worktreeId);
			if (taskStore.requireLanding(landingId).checkedAt > 0) taskStore.updateLanding(landingId, { headSha: head });
		};

		/** Applied once a review attempt ends; the verdict recorded at its start moves the landing. */
		const applyPendingVerdict = (event: TaskSchedulerEvent) => {
			if (event.type !== "task") return;
			const pending = pendingVerdicts.get(event.task.id);
			if (!pending) return;
			if (event.task.status !== "completed") {
				// An interrupted attempt holds its verdict until it resumes (which advances the attempt
				// and voids the verdict below) or dies; a dead one takes it away, so the lead learns to
				// arrange another review instead of waiting for nothing.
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
									{ kind: "feedback", continueIdle: true },
								)
								.catch(() => undefined);
					} catch {
						// The subtask or task is gone; the leaked entry is what this consumed.
					}
				}
				return;
			}
			if (pending.attempt !== event.task.attempt) {
				// The attempt was continued after the reviewer reported: the verdict describes work
				// that no longer exists, so it must not endorse the new attempt's code.
				pendingVerdicts.delete(event.task.id);
				try {
					const task = taskStore.requireTask(taskStore.requireSubtask(pending.subtaskId).taskId);
					if (task.leadAssignmentId)
						void getScheduler()
							.sendAssignment(
								task.leadAssignmentId,
								`复查结论针对第 ${pending.attempt} 次尝试，但该复查已被继续到第 ${event.task.attempt} 次，旧结论不再适用。请重新安排审查，或重新请求交付。`,
								{ kind: "feedback", continueIdle: true },
							)
							.catch(() => undefined);
				} catch {
					// The subtask or task is gone; the leaked entry is what this consumed.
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
					let advanced = false;
					for (const landing of taskStore.listLandings()) {
						if (landing.taskId !== reviewed.taskId || landing.state === "merged" || landing.state === "merging")
							continue;
						if (landing.state !== "rebased") {
							// The landing moved on while the review ran: the pass describes a tree this
							// landing no longer has, so it must not endorse it silently.
							taskStore.updateLanding(landing.id, { state: "checked", checkedAt: 0, requestedAt: 0 });
							continue;
						}
						taskStore.updateLanding(landing.id, { state: "checked", checkedAt: Date.now() });
						advanced = true;
						heldLandGates.add(landing.id);
						raiseHeldLandGates(reviewed.taskId, true);
						// Stamp the head the check just described: a later unchanged re-delivery reuses it.
						void stampLandingHead(landing.id).catch(() => undefined);
					}
					if (
						!advanced &&
						taskStore
							.listLandings()
							.some((landing) => landing.taskId === reviewed.taskId && landing.state !== "merged")
					) {
						const task = taskStore.requireTask(reviewed.taskId);
						if (task.leadAssignmentId)
							void getScheduler()
								.sendAssignment(
									task.leadAssignmentId,
									"复查已通过，但任务的 landing 已不在变基后的状态，通过结论无法应用。请重新安排复查，或重新请求交付。",
									{ kind: "feedback", continueIdle: true },
								)
								.catch(() => undefined);
					}
				} else {
					// An issues or incomplete verdict must not leave the landing stuck in "rebased" with no
					// way forward: it retreats so a fixed re-delivery can restart the flow, and the lead
					// learns what the review found.
					const reviewed = taskStore.requireSubtask(pending.subtaskId);
					const task = taskStore.requireTask(reviewed.taskId);
					const claims = pending.evidence.map((item) => `- ${item.claim}`).join("\n");
					const notRun = pending.notRun.length ? `\n未核验项：${pending.notRun.join("、")}` : "";
					for (const landing of taskStore.listLandings()) {
						if (landing.taskId !== reviewed.taskId || landing.state !== "rebased") continue;
						taskStore.updateLanding(landing.id, { state: "checked", checkedAt: 0, requestedAt: 0 });
					}
					if (task.phase === "integrating") taskStore.moveTask(reviewed.taskId, "active");
					if (task.leadAssignmentId)
						void getScheduler()
							.sendAssignment(
								task.leadAssignmentId,
								`复查结论「${pending.verdict === "issues_found" ? "发现问题" : "复查不完整"}」：landing 已退回，分支回到待改状态。请修复后重新请求交付。${claims ? `\n复查提出的问题：\n${claims}` : ""}${notRun}`,
								{ kind: "feedback", continueIdle: true },
							)
							.catch(() => undefined);
				}
			} catch (error) {
				// A verdict that cannot be recorded is not a decision for the user: the recording rules were
				// already checked at report time, so a failure here means the review's situation changed —
				// the lead learns it and arranges another review.
				const message = `Review verdict could not be recorded: ${error instanceof Error ? error.message : String(error)}`;
				try {
					const task = taskStore.requireTask(taskStore.requireSubtask(pending.subtaskId).taskId);
					if (task.leadAssignmentId)
						void getScheduler()
							.sendAssignment(
								task.leadAssignmentId,
								`复查结论未能记录（${message}）。请重新安排审查，或重新请求交付。`,
								{ kind: "feedback", continueIdle: true },
							)
							.catch(() => undefined);
				} catch {
					// The subtask or task is gone; the leaked entry is what this consumed.
				}
				// The attempt produced no usable review, so it must not end as succeeded in the store;
				// a verdict-carrying report leaves the subtask running until this settles it, and
				// finish (which runs after this) only touches running or interrupted subtasks.
				try {
					const subtask = taskStore.subtaskByAssignment(event.task.id);
					if (subtask && (subtask.state === "running" || subtask.state === "interrupted"))
						taskStore.moveSubtask(subtask.id, "failed");
				} catch {
					// The subtask is gone; the notification above is what this consumed.
				}
			}
		};
		/** Landings whose re-check passed while their task was waiting on another answer: their second gate is held. */
		const heldLandGates = new Set<string>();
		/**
		 * Raise the second merge gate of a task's held landings. A task with another open item keeps
		 * the gate held until that item is answered (or the lead re-raises it with orchestrator_approve);
		 * `tellLead` says so to the lead the first time.
		 */
		const raiseHeldLandGates = (taskId: string, tellLead = false) => {
			for (const landingId of heldLandGates) {
				const landing = taskStore.listLandings().find((candidate) => candidate.id === landingId);
				if (!landing || landing.taskId !== taskId) continue;
				if (landing.state !== "checked" || !landing.requestedAt) {
					heldLandGates.delete(landingId);
					continue;
				}
				try {
					raiseLandingApproval(taskStore, landingId);
					heldLandGates.delete(landingId);
				} catch (error) {
					if (taskStore.openPending().some((item) => item.landingId === landingId)) {
						// The gate is already raised under this landing's own pending; the hold is redundant.
						heldLandGates.delete(landingId);
						continue;
					}
					const open = taskStore.openPending().find((item) => item.taskId === taskId);
					const lead = taskStore.requireTask(taskId).leadAssignmentId;
					const message = error instanceof Error ? error.message : String(error);
					if (open) {
						// Held behind the task's other answer; answering it re-raises this gate, so the
						// hold survives and only the first wait is announced.
						if (tellLead && lead)
							void steerAssignment(
								lead,
								`复查已通过，landing ${landingId} 已是 checked。第二道合并闸门要等任务当前的待决定项「${open.question}」回答后才会提出。`,
							).catch(() => undefined);
					} else {
						// Nothing else holds the gate: the raise failed on its own merits, and re-raising
						// now would hit the same refusal. Drop the hold and say why — a silently dropped
						// gate is how a passed re-check stalls without a trace.
						heldLandGates.delete(landingId);
						if (lead)
							void steerAssignment(
								lead,
								`复查已通过，landing ${landingId} 已是 checked，但第二道合并闸门没能提出：${message}。请先消除这个原因，再用 orchestrator_approve 重新提出。`,
							).catch(() => undefined);
					}
				}
			}
		};
		scheduler.subscribe((event) => {
			// A review verdict is registered before the reviewer's subtask is settled: the store only
			// says "succeeded" for an attempt whose outcome actually landed, and a verdict that fails
			// to register below marks the subtask failed instead.
			applyPendingVerdict(event);
			// Scheduler statuses end in the store: every finished or interrupted assignment updates
			// the subtask that assignment runs, whatever the role.
			if (event.type === "task") {
				const before = taskStore.subtaskByAssignment(event.task.id)?.state;
				const settled = dispatcher.finish(event.task);
				// A worker that just succeeded is committed by the harness on the task branch.
				if (
					worktreeManager &&
					settled?.role === "worker" &&
					settled.state === "succeeded" &&
					before !== "succeeded"
				)
					void settleWorkerSubtask({
						store: taskStore,
						worktrees: worktreeManager,
						subtaskId: settled.id,
						objective: event.task.request.task,
					})
						.then(async (notes) => {
							const lead = taskStore.requireTask(settled.taskId).leadAssignmentId;
							if (notes.length && lead) await steerAssignment(lead, notes.join("\n"));
						})
						// The facts are on the subtask already; a lead that is gone or stopping just misses the note.
						.catch(() => undefined);
			}
			applyPendingVerdict(event);
		});
		/** The supervisor raised or withdrew a pending item; the UI refreshes its window and attention. */
		const pendingListeners = new Set<() => void>();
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
			onPendingChanged: () => {
				for (const listener of pendingListeners) listener();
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
		/**
		 * Start a task: give it its worktree (once; a restarted task keeps it) and lead, dispatch the
		 * lead, and move it to drafting. A failure leaves the worktree for the user to delete.
		 */
		const startTask = async (taskId: string) => {
			const task = taskStore.requireTask(taskId);
			let worktreeId = task.worktreeId;
			if (!worktreeId) {
				if (worktreeManager) {
					// A legacy task records the commit its worktree branches from.
					worktreeId = (
						await worktreeManager.create({ name: task.title, ...(task.baseSha ? { baseRef: task.baseSha } : {}) })
					).id;
					await worktreeManager.refreshNames();
				} else worktreeId = "root";
				taskStore.setTaskWorktree(task.id, worktreeId);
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
			// A born-frozen task skips drafting: its lead executes the frozen expectation directly.
			const frozen = taskStore.requireTask(task.id).frozenAt !== 0;
			await getScheduler().sendAssignment(
				assignment.id,
				frozen
					? "任务的预期在创建时已被用户确认并冻结，无需再起草或提问；用 orchestrator_subtask_create 派 planner 或 worker 开始执行。"
					: undefined,
			);
			if (!frozen && taskStore.requireTask(task.id).phase === "queued") taskStore.moveTask(task.id, "drafting");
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
						{ kind: "feedback", continueIdle: true },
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
		const recheckAnchor = (taskId: string) =>
			taskStore
				.subtasksOf(taskId)
				.reverse()
				.find((subtask) => subtask.assignmentId && (subtask.role === "worker" || subtask.role === "planner"));

		const dispatchLandingRecheck = async (landing: Landing) => {
			const task = taskStore.requireTask(landing.taskId);
			const anchor = recheckAnchor(landing.taskId);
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
			// No reviewable subtask means no re-check can ever run: without this check, approving the
			// first gate would loop forever — the dispatch fails, the landing retreats, the lead
			// re-delivers, and the user approves the same gate again. It fails fast here instead, with
			// one question the user answers once.
			if (!recheckAnchor(landing.taskId)?.assignmentId) {
				if (task.phase === "integrating") taskStore.moveTask(landing.taskId, "active");
				if (task.leadAssignmentId)
					void getScheduler()
						.sendAssignment(
							task.leadAssignmentId,
							`landing ${landingId} 无法复查：任务没有任何已派发的 worker/planner 子任务可供 reviewer 锚定。请补派能覆盖交付内容的子任务，然后重新请求交付。`,
							{ kind: "feedback", continueIdle: true },
						)
						.catch(() => undefined);
				taskStore.addPending({
					taskId: landing.taskId,
					category: "acceptance",
					kind: "question",
					question: `任务「${task.title}」交付了，但没有任何已派发的 worker/planner 子任务，reviewer 无从复查，合并流程无法继续。让编排者补派后重新交付，或取消该任务。`,
					options: [{ id: "o1", label: "继续", effect: "编排者补派可复查的子任务后重新请求交付" }],
					blocking: "task",
					blocksWhat: ["合入主线"],
				});
				return;
			}
			await mergeQueue.request(landingId);
			const sendBack = async (text: string) => {
				// The landing retreats past the first gate, so the next cycle re-raises "landing_request"
				// instead of reusing the stale approval.
				taskStore.updateLanding(landingId, { state: "checked", checkedAt: 0, requestedAt: 0 });
				if (taskStore.requireTask(landing.taskId).phase === "integrating")
					taskStore.moveTask(landing.taskId, "active");
				// Only the lead knows which worker can resolve this; an unscheduled packetless dispatch
				// would be rejected outright, so the resolution is the lead's to arrange.
				if (task.leadAssignmentId)
					await getScheduler().sendAssignment(task.leadAssignmentId, text, { kind: "ruling", continueIdle: true });
			};
			let rebased: RebaseOutcome;
			try {
				rebased = await mergeQueue.rebase(landingId);
			} catch (error) {
				const message = error instanceof Error ? error.message : String(error);
				await sendBack(
					`用户批准纳入合并，但把分支移到主线上失败：landing 已回退，分支保持原样（${message}）。处理后重新请求交付。`,
				);
				return;
			}
			if (rebased.state === "conflict") {
				// The harness already aborted the rebase and laid the branch's changes onto the mainline;
				// what is left is ordinary file editing that a worker can do.
				await sendBack(
					`用户批准纳入合并，但 rebase 冲突：harness 已中止 rebase，并把本分支的改动作为未提交的修改重放到主线之上（原分支头保存在 refs/vanora/reapplied/${landing.worktreeId}）。冲突文件里留有冲突标记：${rebased.conflicts.join("、")}。请派 worker 只编辑这些文件、去掉冲突标记并合出正确内容（不要运行任何 git 命令）；worker 成功后由 harness 提交，然后重新请求交付。`,
				);
				return;
			}
			try {
				await dispatchLandingRecheck(landing);
			} catch (error) {
				// The first-gate approval is already consumed: a re-check that never dispatches would
				// otherwise strand the landing in "rebased" with nobody told. Retreating past gate one
				// makes the next cycle redo the flow; the rebase repeats as already-integrated.
				const message = error instanceof Error ? error.message : String(error);
				await sendBack(
					`用户批准纳入合并，但派发复查失败：landing 已回退到第一道闸门之前（${message}）。分支保留 rebase 后的改动，处理后重新请求交付。`,
				);
			}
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
							{ kind: "ruling", continueIdle: true },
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
				{ kind: "ruling", continueIdle: true },
			);
			// Task done: its drafts go, the lead stops and the next queued task gets in; the worktree stays.
			if (entry) {
				await deleteHost.onTaskClosed?.(task.id);
				await removeScratch(projectRoot, root.sessionId, task.id).catch(() => undefined);
			}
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
			// Stopping returns at once (root tools share this host); removal waits for the runs to end.
			stopSubtask: async (subtaskId) => {
				await dispatcher.stop(subtaskId).catch(() => undefined);
			},
			checkWorktreeRemovable: worktreeManager
				? async (worktreeId, stopping) => {
						const user = getScheduler()
							.list()
							.find(
								(assignment) =>
									assignment.worktreeId === worktreeId &&
									["created", "queued", "running"].includes(assignment.status) &&
									!stopping.includes(assignment.id),
							);
						if (user)
							throw new Error(
								`Worktree ${worktreeId} is still used by a running ${user.request.role} assignment`,
							);
						await worktreeManager.assertRemovable(worktreeId);
					}
				: undefined,
			removeWorktree: worktreeManager
				? async (worktreeId) => {
						const scheduler = getScheduler();
						// A run that was already told to stop (a cancelled subtask of an abandoned task) still
						// holds the worktree until it ends; wait for those, refuse only live work.
						await Promise.all(
							scheduler
								.list()
								.filter(
									(assignment) =>
										assignment.worktreeId === worktreeId &&
										!["created", "queued", "running"].includes(assignment.status),
								)
								.map((assignment) => scheduler.whenSettled(assignment.id)),
						);
						if (scheduler.isWorktreeInUse(worktreeId))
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
			removeAgent: async (assignmentId) => {
				const scheduler = getScheduler();
				const agentId = scheduler.inspect(assignmentId).agentId;
				await scheduler.closeAssignment(assignmentId);
				// The host records the deletion on the root, so a restore never reopens the child.
				if (agentId && scheduler.host.list().some((child) => child.id === agentId))
					await scheduler.host.delete(agentId);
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
					...(input.prohibitions?.length ? { prohibitions: input.prohibitions } : {}),
					...(input.expectation ? { expectation: input.expectation, lease: input.lease ?? [] } : {}),
				});
				// Over the in-flight limit the task keeps its queue place; it starts when a slot frees.
				if (task.phase === "queued") return { taskId: task.id };
				return startTask(task.id);
			},
			// Root-only: a started task's amendment keeps the task on its branch; the stopped runs
			// settle before their leftover work is committed, then the lead re-enters the round.
			settleTaskWork: async (taskId) => {
				const scheduler = getScheduler();
				const assignments = taskStore
					.subtasksOf(taskId)
					.flatMap((subtask) => (subtask.assignmentId ? [subtask.assignmentId] : []));
				const agents: string[] = [];
				for (const assignmentId of assignments) {
					try {
						const agentId = scheduler.inspect(assignmentId).agentId;
						if (agentId && scheduler.host.inspect(agentId).execution === "running") agents.push(agentId);
					} catch {
						// An assignment the host no longer knows has no run left to wait for.
					}
				}
				return commitAfterRunsStop(
					taskId,
					`任务 ${taskId} 的预期变更回到草拟；停止前留在 worktree 里的改动由 harness 提交，仍属本任务分支。`,
					assignments,
					agents,
				);
			},
			// Root-only: a restored task needs its worktree to still exist.
			worktreeExists: worktreeManager
				? async (worktreeId) => !!(await worktreeManager.resolveWorktree(worktreeId))
				: async (worktreeId) => worktreeId === "root",
			startTask,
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
			// Root-only: a standalone mainline worker works directly in the primary worktree — the
			// user's own checkout — under no task, no slot and no git guard.
			dispatchMainline: async (input) => {
				const assignment = await getScheduler().createAssignment({
					role: input.role,
					task: input.task,
					skipPlanningReason: "Direct mainline work the user asked for",
					assignmentPacket: input.packet as TaskRequest["assignmentPacket"],
				});
				const sent = await getScheduler().sendAssignment(assignment.id);
				return { assignmentId: sent.id, state: sent.status };
			},
		});
		for (const tool of rootTools) root.registerCustomTool(tool);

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
		/** Route an answered pending item to whoever acts on it. */
		const routeAnswer = async (item: PendingItem, answer: string): Promise<void> => {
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
						{ kind: "answer", continueIdle: true },
					);
					return;
				}
				await getScheduler().sendAssignment(
					task.leadAssignmentId,
					`用户没有确认预期，回答是：「${answer}」。请据此修改预期并再次提交。`,
					{ kind: "answer", continueIdle: true },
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
					// The landing records the mainline commit the branch sits on, as a SHA.
					const worktreeId = task.worktreeId ?? "root";
					const baseSha =
						existing || !worktreeManager || worktreeId === "root"
							? undefined
							: await worktreeManager.mergeBase("root", worktreeId).catch(() => undefined);
					const landing =
						existing ??
						taskStore.addLanding({ taskId: item.taskId, worktreeId, ...(baseSha ? { baseSha } : {}) });
					// A re-delivery is new content on the branch: whatever gates its old content already
					// passed restart, so a mid-flow landing cannot land without a fresh rebase and re-check.
					// Unchanged content is the exception: the recorded check still describes this exact
					// tree, so it is reused and only the second gate is asked.
					let unchanged = false;
					if (
						existing &&
						existing.state === "checked" &&
						existing.checkedAt > 0 &&
						existing.headSha &&
						worktreeManager
					) {
						const head = await worktreeManager.headCommit(worktreeId).catch(() => undefined);
						const mainline = await worktreeManager.headCommit("root").catch(() => undefined);
						unchanged =
							head !== undefined &&
							head === existing.headSha &&
							(!existing.baseSha || mainline === existing.baseSha);
					}
					if (landing.state !== "merging") {
						if (unchanged) {
							taskStore.updateLanding(landing.id, { requestedAt: Date.now() });
							heldLandGates.add(landing.id);
							raiseHeldLandGates(item.taskId, true);
						} else {
							taskStore.updateLanding(landing.id, {
								state: "checked",
								checkedAt: Date.now(),
								...(landing.requestedAt !== undefined ? { requestedAt: undefined } : {}),
							});
							// The check now describes this content: stamp the branch head so the next
							// unchanged re-delivery can recognize it.
							if (worktreeManager)
								void worktreeManager
									.headCommit(worktreeId)
									.then((head) => {
										if (taskStore.requireLanding(landing.id).checkedAt > 0)
											taskStore.updateLanding(landing.id, { headSha: head });
									})
									.catch(() => undefined);
						}
					}
					await getScheduler().sendAssignment(
						task.leadAssignmentId,
						unchanged
							? `用户批准了交付${chosenText}：分支与主线都没变，上一次复查的结论仍然有效，已直接提出第二道合并闸门，无需重新复查。`
							: `用户批准了交付${chosenText}：验收结论已记录，分支已作为 landing 登记（checked）。${chosen?.branch ? "请把所选方案的分支内容落到任务分支后再走合入。" : ""}合并走两道人工闸门。`,
						{ kind: "answer", continueIdle: true },
					);
					return;
				}
				await getScheduler().sendAssignment(
					task.leadAssignmentId,
					`用户没有批准交付，回答是：「${answer}」。请修改工作后再次请求交付。`,
					{ kind: "answer", continueIdle: true },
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
							{ kind: "ruling", continueIdle: true },
						);
					return;
				}
				if (item.kind === "landing_land") await landLanding(item.landingId);
				else await admitLanding(item.landingId);
				return;
			}
			// The project's capture declaration: the answer is written to project settings and the
			// lead resubmits its draft, whose visuals then take the confirmed mode.
			if (item.kind === "question" && item.blocksWhat?.includes(CAPTURE_BLOCKS) && item.taskId) {
				const confirmed = captureFromAnswer(answer, item.options, CONFIRM_ANSWERS);
				if (!confirmed) {
					taskStore.addPending({
						taskId: item.taskId,
						category: item.category,
						kind: "question",
						question: `没能从回答「${answer}」认出采集方式，请选一个选项。\n${item.question}`,
						options: item.options,
						blocking: item.blocking,
						blocksWhat: [CAPTURE_BLOCKS],
					});
					return;
				}
				let stored = "已写入仓库根的项目配置";
				try {
					// The settings file sits in the root worktree; an untracked file there would block
					// every landing, so it is kept out of Git first (a tracked one is refused instead).
					await excludeFromGit(projectRoot, `${CONFIG_DIR_NAME}/settings.json`);
					captureSettings.setProjectOrchestrationCapture({
						mode: confirmed.mode,
						source: confirmed.source,
						confirmedAt: new Date().toISOString(),
					});
				} catch (error) {
					sessionCapture = { mode: confirmed.mode };
					stored = `项目配置写不进去（${error instanceof Error ? error.message : String(error)}），本会话内有效`;
				}
				const lead = taskStore.requireTask(item.taskId).leadAssignmentId;
				if (lead)
					await getScheduler().sendAssignment(
						lead,
						`用户确认了本项目的界面采集方式：${confirmed.mode}（${stored}）。请用 orchestrator_expectation 重新提交预期草稿；没写 capture 的界面按 ${confirmed.mode} 采集${confirmed.mode === "none" ? "，交付时每个界面都要给出带文件行号的事实、未核实清单、建议与依据" : ""}。`,
						{ kind: "answer", continueIdle: true },
					);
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
					{ triggerTurn: true, deliverAs: "steer" },
				);
				return;
			}
			const task = taskStore.requireTask(item.taskId);
			if (!task.leadAssignmentId) return;
			await getScheduler().sendAssignment(task.leadAssignmentId, `Decision on "${item.question}": ${answer}`, {
				kind: "answer",
				continueIdle: true,
			});
		};
		return {
			scheduler,
			deleteNode: (target) => deleteNode(deleteHost, target),
			worktreeName: (id) => (id === "root" ? "root" : worktreeManager?.cachedName(id)),
			refreshWorktreeNames: async () => {
				await worktreeManager?.refreshNames();
			},
			deletedAgents: () =>
				new Set(
					root.sessionManager
						.getEntries()
						.flatMap((entry) =>
							entry.type === "custom" &&
							entry.customType === HOST_CHILD_DELETED &&
							typeof entry.data === "string"
								? [entry.data]
								: [],
						),
				),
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
			// The task tree hides what the user cancelled; the root still sees what it can take back.
			abandonedTasks: () =>
				taskStore
					.allTasks()
					.filter((task) => task.phase === "abandoned")
					.map((task) => ({
						taskId: task.id,
						title: task.title,
						...(task.settledAt ? { settledAt: task.settledAt } : {}),
					})),
			pendingItems: () => taskStore.openPending().map((item) => ({ ownerId: root.sessionId, item })),
			answeredPending: (taskId) => taskStore.answeredPending(taskId),
			healthFacts: () => supervisor?.facts() ?? [],
			subscribePendingChanges: (listener) => {
				pendingListeners.add(listener);
				return () => {
					pendingListeners.delete(listener);
				};
			},
			pendingDecisions: () => taskStore.openPending().length,
			answerPending: async (pendingId, answer) => {
				const item = taskStore.openPending().find((candidate) => candidate.id === pendingId);
				if (!item) throw new Error(`Unknown pending decision: ${pendingId}`);
				taskStore.answerPending(pendingId, answer);
				try {
					await routeAnswer(item, answer);
				} catch (error) {
					// The answer is recorded but routing failed: put the open question back so the user
					// can answer again instead of a silent slot that consumed their answer.
					taskStore.restorePending(item);
					throw error;
				} finally {
					// The answer frees the task's one open slot: a second merge gate held behind it rises now.
					if (item.taskId) raiseHeldLandGates(item.taskId);
				}
			},
			taskTrees: () => {
				// A cancelled task is gone from the user's view; abandonedTasks lists what is restorable.
				return taskStore
					.allTasks()
					.filter((task) => task.phase !== "abandoned")
					.map((task) => {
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
											Math.max(
												task.settledAt ?? 0,
												...(task.doneResults ?? []).map((result) => result.at),
											) || undefined,
									}
								: {}),
							worktrees: [
								{
									worktreeId,
									...(worktreeName ? { worktreeName } : {}),
									subtasks: subtasks.map(
										(
											subtask,
										): {
											id: string;
											role: Subtask["role"];
											state: Subtask["state"];
											assignmentId?: string;
											attempt: number;
											ref?: string;
											objective?: string;
										} => {
											const objective = oneLiner(objectiveOf(subtask.id));
											return {
												id: subtask.id,
												role: subtask.role,
												state: subtask.state,
												...(subtask.assignmentId ? { assignmentId: subtask.assignmentId } : {}),
												attempt: subtask.attempt,
												...(subtask.ref ? { ref: subtask.ref } : {}),
												...(objective ? { objective } : {}),
											};
										},
									),
								},
							],
						};
					});
			},
			...(worktrees ? { worktrees } : {}),
			refreshTools,
			async dispose() {
				supervisor?.dispose();
				await getScheduler().dispose();
				// The session ends: its drafts go with it.
				await removeScratch(projectRoot, root.sessionId).catch(() => undefined);
			},
		};
	} catch (error) {
		supervisor?.dispose();
		if (scheduler) await scheduler.dispose();
		else await host.dispose();
		throw error;
	}
}
