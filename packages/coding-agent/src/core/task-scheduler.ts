import { randomUUID } from "node:crypto";
import { isAbsolute, resolve } from "node:path";
import { StringEnum } from "@vanora/ai";
import { type Static, Type } from "typebox";
import { Value } from "typebox/value";
import { AGENT_ROLE_SCHEMAS, type AgentRole, AgentRoleSchema } from "./agent-roles.ts";
import type { AgentSession } from "./agent-session.ts";
import { HealthBoard, processHealth } from "./health.ts";
import { JOB_RESULT, type JobSnapshot, jobResultText, routeJobResults } from "./jobs.ts";
import { ProgressTracker } from "./progress.ts";
import { providerCooldown } from "./provider-cooldown.ts";
import type { SessionHost, SessionHostEvent, SubagentResult } from "./session-host.ts";
import { ChildSchema, HOST_CHILD } from "./session-host-state.ts";
import type { SessionEntry } from "./session-manager.ts";
import type { SettingsManager } from "./settings-manager.ts";
import { buildStatus, removeStatusFile, STATUS_HEARTBEAT_MS, writeStatusFile } from "./status.ts";
import type { HealthFact } from "./supervisor.ts";

export const TASK_ENTRY = "vanora.orchestrator.task";
/**
 * Read-only legacy entry written before an assignment became the logical task. Its only reader is the
 * one-way restore migration below, which copies planner linkage onto assignments. Nothing writes it.
 */
export const LEGACY_TASK_GROUP_ENTRY = "vanora.orchestrator.task-group";
export const TASK_ATTEMPT_ENTRY = "vanora.orchestrator.attempt";
export const TASK_REPORT = "vanora.orchestrator.report";
export const AGENT_MESSAGE = "vanora.orchestrator.message";

const VerificationStepSchema = Type.Object(
	{
		command: Type.String({ minLength: 1, maxLength: 1000 }),
		expected: Type.String({ minLength: 1, maxLength: 1000 }),
	},
	{ additionalProperties: false },
);

const workerExecutionFields = {
	goal: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
	files: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 100 })),
	symbols: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 500 }), { maxItems: 100 })),
	instructions: Type.Optional(Type.String({ minLength: 1, maxLength: 8000 })),
	scope: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
	constraints: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
	acceptance: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
	verification: Type.Optional(Type.Array(VerificationStepSchema, { maxItems: 50 })),
};
const WorkerExecutionFieldsSchema = Type.Object(workerExecutionFields, { additionalProperties: false });

export const ScoutAssignmentPacketSchema = Type.Object(
	{
		role: AGENT_ROLE_SCHEMAS.scout,
		question: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
		targets: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		evidenceRequirements: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		findingsTopic: Type.Optional(Type.String({ minLength: 1, maxLength: 200 })),
		deliverable: Type.Optional(Type.String({ maxLength: 1000 })),
	},
	{ additionalProperties: false },
);

export const PlannerAssignmentPacketSchema = Type.Object(
	{
		role: AGENT_ROLE_SCHEMAS.planner,
		goal: Type.Optional(Type.String({ minLength: 1, maxLength: 4000 })),
		scope: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		inputs: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		requiredOutputs: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
	},
	{ additionalProperties: false },
);

export const WorkerExecutionPacketSchema = Type.Object(
	{
		role: AGENT_ROLE_SCHEMAS.worker,
		...workerExecutionFields,
		dependencies: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 100 }), { maxItems: 100 })),
	},
	{ additionalProperties: false },
);

export const ReviewerAssignmentPacketSchema = Type.Object(
	{
		role: AGENT_ROLE_SCHEMAS.reviewer,
		target: Type.Optional(Type.String({ minLength: 1, maxLength: 2000 })),
		scope: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		acceptance: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 })),
		deliverable: Type.Optional(Type.String({ maxLength: 1000 })),
	},
	{ additionalProperties: false },
);

const LegacyReviewerAssignmentPacketSchema = Type.Object(
	{
		role: AGENT_ROLE_SCHEMAS.reviewer,
		reviewedAssignmentId: Type.String({ minLength: 1 }),
		target: Type.String({ minLength: 1, maxLength: 2000 }),
		scope: Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 }),
		acceptance: Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 }),
		evidenceRequirements: Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 50 }),
		deliverable: Type.Literal("passed_issues_found_or_incomplete_with_evidence"),
	},
	{ additionalProperties: false },
);
type LegacyReviewerAssignmentPacket = Static<typeof LegacyReviewerAssignmentPacketSchema>;
const LegacyReviewEvidenceSchema = Type.Object(
	{
		claim: Type.String({ minLength: 1, maxLength: 4000 }),
		validationCallId: Type.Optional(Type.String({ minLength: 1 })),
	},
	{ additionalProperties: false },
);
const LegacyReviewRecordSchema = Type.Object(
	{
		reviewerAssignmentId: Type.String({ minLength: 1 }),
		reviewedAttempt: Type.Integer({ minimum: 1 }),
		outcome: StringEnum(["passed", "issues_found", "incomplete"] as const),
		scope: Type.Array(Type.String()),
		evidence: Type.Array(LegacyReviewEvidenceSchema),
		validationCallId: Type.Optional(Type.String({ minLength: 1 })),
		recordedAt: Type.String({ minLength: 1 }),
	},
	{ additionalProperties: false },
);
type LegacyReviewRecord = Static<typeof LegacyReviewRecordSchema>;

/** A lead runs one task using any context and scout findings supplied at startup. */
export const LeadAssignmentPacketSchema = Type.Object(
	{
		role: AGENT_ROLE_SCHEMAS.lead,
		objective: Type.String({ minLength: 1, maxLength: 4000 }),
		context: Type.Optional(Type.Array(Type.String(), { maxItems: 50 })),
		scoutFindings: Type.Optional(Type.Array(Type.String(), { maxItems: 50 })),
	},
	{ additionalProperties: false },
);

export const AssignmentPacketSchema = Type.Union([
	LeadAssignmentPacketSchema,
	ScoutAssignmentPacketSchema,
	PlannerAssignmentPacketSchema,
	WorkerExecutionPacketSchema,
	ReviewerAssignmentPacketSchema,
]);

export type WorkerExecutionFields = Static<typeof WorkerExecutionFieldsSchema>;
export type WorkerExecutionPacket = Static<typeof WorkerExecutionPacketSchema>;
export type AssignmentPacket = Static<typeof AssignmentPacketSchema>;

export interface ResolvedPlannerStep {
	status: "ready" | "needs_root_decision";
	step: WorkerExecutionFields & { id: string; dependencies: string[] };
	rootDecisions: Array<{
		id: string;
		issue: string;
		whyBlocked: string;
		rootAction: string;
		requiredInput: string;
		evidence: string[];
	}>;
}

export const TaskRequestSchema = Type.Object({
	role: AgentRoleSchema,
	/** Owning harness task, when this assignment was dispatched as one of its subtasks. */
	ownerTaskId: Type.Optional(Type.String({ minLength: 1 })),
	title: Type.Optional(Type.String({ minLength: 1, maxLength: 160 })),
	task: Type.String({ minLength: 1, maxLength: 16000 }),
	context: Type.Optional(Type.Array(Type.String(), { maxItems: 50 })),
	scoutFindings: Type.Optional(Type.Array(Type.String(), { maxItems: 50 })),
	acceptance: Type.Optional(Type.Array(Type.String(), { maxItems: 50 })),
	dependsOn: Type.Optional(Type.Array(Type.String(), { maxItems: 50 })),
	scope: Type.Optional(Type.String()),
	worktreeId: Type.Optional(Type.String({ minLength: 1 })),
	plannerPath: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
	skipPlanningReason: Type.Optional(Type.String({ maxLength: 500 })),
	planStepId: Type.Optional(Type.String({ minLength: 1, maxLength: 100 })),
	assignmentPacket: Type.Optional(AssignmentPacketSchema),
});
export type TaskRequest = Static<typeof TaskRequestSchema>;

/** What a message delivered into an assignment's session is; the kind alone decides how it is injected. */
export const MESSAGE_KINDS = ["answer", "feedback", "report", "question", "ruling", "peer", "job"] as const;
export type MessageKind = (typeof MESSAGE_KINDS)[number];
/** steer: between two tool calls of the current turn; queue: with the recipient's next turn. */
export type InjectionMode = "steer" | "queue";
/**
 * The one classification of messages: the user's answers, upper feedback, child reports and
 * questions, integration rulings and the agent's own finished background jobs interrupt; peer
 * messages between children wait their turn.
 */
export const MESSAGE_MODE: Readonly<Record<MessageKind, InjectionMode>> = {
	answer: "steer",
	feedback: "steer",
	report: "steer",
	question: "steer",
	ruling: "steer",
	peer: "queue",
	job: "steer",
};
/** Unread entries are always kept; read ones are trimmed oldest first past this size. */
const INBOX_LIMIT = 100;

/**
 * One message delivered into an assignment's session. `deliveredAt` is when it was queued into
 * the session; `readAt` is when it entered the model's context. `deliveredTurn` counts the
 * recipient's finished turns at delivery, so an entry left unread across more than one of them is
 * `possiblyStale`.
 */
export const InboxEntrySchema = Type.Object(
	{
		messageId: Type.String({ minLength: 1, maxLength: 200 }),
		seq: Type.Integer({ minimum: 1 }),
		mode: StringEnum(["steer", "queue"] as const),
		kind: StringEnum(MESSAGE_KINDS),
		from: Type.Optional(Type.String({ minLength: 1 })),
		text: Type.String({ minLength: 1, maxLength: 16000 }),
		deliveredAt: Type.String({ minLength: 1 }),
		deliveredTurn: Type.Integer({ minimum: 0 }),
		readAt: Type.Optional(Type.String({ minLength: 1 })),
		possiblyStale: Type.Optional(Type.Boolean()),
	},
	{ additionalProperties: false },
);
export type InboxEntry = Static<typeof InboxEntrySchema>;

export interface PostOptions {
	/** Classifies the message; its injection mode follows from MESSAGE_MODE. Defaults to feedback. */
	kind?: MessageKind;
	/** Idempotency key within the assignment; generated when omitted. */
	messageId?: string;
	/** The sending session; omitted means the harness itself. */
	from?: string;
}

export interface SendAssignmentOptions extends PostOptions {
	signal?: AbortSignal;
	/**
	 * Start a new attempt carrying the message when the assignment is not running. Without it a
	 * message to a settled assignment waits in its inbox for whatever runs it next.
	 */
	continueIdle?: boolean;
}

/** Finished turns of a session: every turn ends in an assistant message that calls no tool. */
function finishedTurns(session: AgentSession): number {
	let turns = 0;
	for (const entry of session.sessionManager.getEntries()) {
		if (entry.type === "message" && entry.message.role === "assistant" && entry.message.stopReason !== "toolUse")
			turns++;
	}
	return turns;
}

function inboxReference(details: unknown): { assignmentId: string; messageId: string } | undefined {
	if (typeof details !== "object" || details === null) return undefined;
	const record = details as Record<string, unknown>;
	return typeof record.assignmentId === "string" && typeof record.messageId === "string"
		? { assignmentId: record.assignmentId, messageId: record.messageId }
		: undefined;
}

export const AssignmentSchema = Type.Object({
	id: Type.String(),
	ownerId: Type.String(),
	request: TaskRequestSchema,
	status: StringEnum([
		"created",
		"queued",
		"running",
		"reported",
		"completed",
		"failed",
		"cancelled",
		"interrupted",
		"stalled",
	] as const),
	agentId: Type.Optional(Type.String()),
	// @deprecated Legacy restore only: read by the one-way TASK_GROUP_ENTRY migration; never written.
	taskGroupId: Type.Optional(Type.String()),
	worktreeId: Type.Optional(Type.String()),
	/** The branch the assignment's worktree checks out; the git guard scopes ref changes to it. */
	branch: Type.Optional(Type.String({ minLength: 1 })),
	plannerPath: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
	skipPlanningReason: Type.Optional(Type.String({ maxLength: 500 })),
	planStepId: Type.Optional(Type.String({ minLength: 1, maxLength: 100 })),
	assignmentPacket: Type.Optional(AssignmentPacketSchema),
	scope: Type.Optional(Type.String()),
	anchorId: Type.Optional(Type.String()),
	requestAnchorId: Type.Optional(Type.String()),
	attempt: Type.Integer({ minimum: 1 }),
	message: Type.String(),
	result: Type.Optional(Type.String()),
	error: Type.Optional(Type.String()),
	reviewOutcome: Type.Optional(StringEnum(["passed", "issues_found", "incomplete"] as const)),
	reviewScope: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
	reviewEvidence: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
	reviewNotRun: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
	/** Messages delivered into this assignment's session, in delivery order; unread ones are never trimmed. */
	inbox: Type.Optional(Type.Array(InboxEntrySchema)),
	validations: Type.Optional(
		Type.Array(
			Type.Object({
				callId: Type.String({ minLength: 1 }),
				profile: StringEnum(["check", "diff-check", "test"] as const),
				termination: Type.String(),
				exitCode: Type.Union([Type.Integer(), Type.Null()]),
				snapshotStable: Type.Boolean(),
				startedAt: Type.String(),
				finishedAt: Type.String(),
			}),
			{ maxItems: 100 },
		),
	),
	scoutArchiveStatus: Type.Optional(StringEnum(["pending", "complete", "failed"] as const)),
	scoutArchiveError: Type.Optional(Type.String()),
	/** Rate-limit reruns already spent on this assignment; shared cooldown work, not retry settings. */
	coolingReruns: Type.Optional(Type.Integer({ minimum: 0 })),
});
export type Assignment = Static<typeof AssignmentSchema>;
/** Short grace after the shared cooldown closes so all cooling assignments do not fire on one tick. */
const COOLING_RERUN_GRACE_MS = 1_000;
const COOLING_RERUN_MESSAGE =
	"The previous attempt hit the provider's rate limit until its retries were exhausted; the shared cooldown has now closed. Continue the work from where it stopped.";
export type TaskDelegationResult = Assignment & { reused?: true; duplicateOf?: string; note?: string };

/**
 * Read one persisted assignment snapshot. A snapshot whose only defect is a removed or unknown status
 * value is repaired to `interrupted`, so an obsolete status label cannot make a task unreadable or
 * crash restoration. Every other schema violation stays fatal to the caller.
 */
function normalizeLegacyReviewerPacket(
	value: unknown,
): { packet: unknown; legacy?: LegacyReviewerAssignmentPacket } | undefined {
	if (typeof value !== "object" || value === null || !("role" in value) || value.role !== "reviewer")
		return { packet: value };
	const hasLegacyFields = "reviewedAssignmentId" in value || "evidenceRequirements" in value;
	if (!hasLegacyFields) return { packet: value };
	if (!Value.Check(LegacyReviewerAssignmentPacketSchema, value)) return undefined;
	const legacy = value as LegacyReviewerAssignmentPacket;
	const {
		reviewedAssignmentId: _reviewedAssignmentId,
		evidenceRequirements: _evidenceRequirements,
		...packet
	} = legacy;
	return { packet, legacy };
}

/** Convert removed reviewer snapshot fields and verdict records into the current assignment model. */
function migrateLegacyAssignmentSnapshot(data: unknown): unknown | undefined {
	if (typeof data !== "object" || data === null) return data;
	const source = data as Record<string, unknown>;
	const assignmentPacket = normalizeLegacyReviewerPacket(source.assignmentPacket);
	if (!assignmentPacket) return undefined;
	const request =
		typeof source.request === "object" && source.request !== null
			? (source.request as Record<string, unknown>)
			: undefined;
	const requestPacket = normalizeLegacyReviewerPacket(request?.assignmentPacket);
	if (!requestPacket) return undefined;
	const legacyPackets = [assignmentPacket.legacy, requestPacket.legacy].filter(
		(packet): packet is LegacyReviewerAssignmentPacket => packet !== undefined,
	);
	if (new Set(legacyPackets.map((packet) => packet.reviewedAssignmentId)).size > 1) return undefined;
	const isLegacyReview = legacyPackets.length > 0;
	const hasLegacyTarget = "reviewTargetAssignmentId" in source || "reviewTargetAttempt" in source;
	const hasLegacyValidationId = "validationCallId" in source;
	const hasLegacyReviewRecord = "review" in source;
	const legacyReviewRecord = source.review;
	if (hasLegacyReviewRecord && !Value.Check(LegacyReviewRecordSchema, legacyReviewRecord)) return undefined;
	const legacyReview = hasLegacyReviewRecord ? (legacyReviewRecord as LegacyReviewRecord) : undefined;
	const reviewEvidence = source.reviewEvidence;
	const legacyEvidence = Array.isArray(reviewEvidence)
		? reviewEvidence.map((item) => (typeof item === "object" && item !== null ? item : undefined))
		: [];
	const hasLegacyEvidence = legacyEvidence.some((item) => item !== undefined);
	if (!isLegacyReview && !hasLegacyTarget && !hasLegacyValidationId && !hasLegacyEvidence && !hasLegacyReviewRecord)
		return data;

	const targetId = source.reviewTargetAssignmentId;
	if (
		targetId !== undefined &&
		(typeof targetId !== "string" ||
			targetId.length === 0 ||
			legacyPackets.some((packet) => packet.reviewedAssignmentId !== targetId))
	)
		return undefined;
	const targetAttempt = source.reviewTargetAttempt;
	if (targetAttempt !== undefined && (!Number.isInteger(targetAttempt) || (targetAttempt as number) < 1))
		return undefined;
	const validationCallId = source.validationCallId;
	if (validationCallId !== undefined && (typeof validationCallId !== "string" || validationCallId.length === 0))
		return undefined;

	const evidenceLinks: string[] = [];
	const normalizedEvidence: unknown = Array.isArray(reviewEvidence)
		? reviewEvidence.map((item, index) => {
				if (typeof item === "string") return item;
				if (!Value.Check(LegacyReviewEvidenceSchema, item)) return undefined;
				const evidence = item as { claim: string; validationCallId?: string };
				if (evidence.validationCallId) evidenceLinks.push(`${index + 1}: ${evidence.validationCallId}`);
				return evidence.claim;
			})
		: reviewEvidence;
	if (Array.isArray(normalizedEvidence) && normalizedEvidence.some((item) => item === undefined)) return undefined;
	const legacyReviewEvidence = legacyReview?.evidence.map((item, index) => {
		if (item.validationCallId) evidenceLinks.push(`${index + 1}: ${item.validationCallId}`);
		return item.claim;
	});
	if (legacyReview) {
		if (source.attempt !== legacyReview.reviewedAttempt) return undefined;
		if (source.reviewOutcome !== undefined && source.reviewOutcome !== legacyReview.outcome) return undefined;
		if (source.reviewScope !== undefined && JSON.stringify(source.reviewScope) !== JSON.stringify(legacyReview.scope))
			return undefined;
		if (
			normalizedEvidence !== undefined &&
			JSON.stringify(normalizedEvidence) !== JSON.stringify(legacyReviewEvidence)
		)
			return undefined;
	}

	const evidenceRequirements = [...new Set(legacyPackets.flatMap((packet) => packet.evidenceRequirements))];
	const legacyTargetId = targetId ?? legacyPackets[0]?.reviewedAssignmentId;
	const noteParts = [
		...(legacyTargetId === undefined ? [] : [`Legacy reviewer target assignment: ${legacyTargetId}.`]),
		...(targetAttempt === undefined ? [] : [`Legacy reviewer target attempt: ${targetAttempt}.`]),
		...(evidenceRequirements.length === 0
			? []
			: [`Legacy reviewer evidence requirements: ${JSON.stringify(evidenceRequirements)}.`]),
		...(evidenceLinks.length === 0
			? []
			: [`Legacy review evidence validation links (evidence order): ${JSON.stringify(evidenceLinks)}.`]),
		...(validationCallId === undefined ? [] : [`Legacy reviewer validation call: ${validationCallId}.`]),
		...(legacyReview === undefined
			? []
			: [
					`Legacy review record: reviewer assignment ${legacyReview.reviewerAssignmentId}, attempt ${legacyReview.reviewedAttempt}, recorded at ${legacyReview.recordedAt}.`,
					...(legacyReview.validationCallId === undefined
						? []
						: [`Legacy review validation call: ${legacyReview.validationCallId}.`]),
				]),
	];
	const context = request?.context;
	if (noteParts.length > 0 && context !== undefined && (!Array.isArray(context) || context.length >= 50))
		return undefined;
	if (noteParts.length > 0 && Array.isArray(context) && context.some((item) => typeof item !== "string"))
		return undefined;
	const note = noteParts.join(" ");
	const normalizedRequest = request
		? {
				...request,
				...(requestPacket.legacy ? { assignmentPacket: requestPacket.packet } : {}),
				...(note ? { context: [...((context as string[] | undefined) ?? []), note] } : {}),
			}
		: undefined;
	const {
		reviewTargetAssignmentId: _reviewTargetAssignmentId,
		reviewTargetAttempt: _reviewTargetAttempt,
		validationCallId: _validationCallId,
		review: _review,
		...current
	} = source;
	return {
		...current,
		...(assignmentPacket.legacy ? { assignmentPacket: assignmentPacket.packet } : {}),
		...(normalizedRequest ? { request: normalizedRequest } : {}),
		...(legacyReview
			? {
					reviewOutcome: legacyReview.outcome,
					reviewScope: legacyReview.scope,
					reviewEvidence: legacyReviewEvidence,
				}
			: hasLegacyEvidence
				? { reviewEvidence: normalizedEvidence }
				: {}),
	};
}

function readAssignmentSnapshot(data: unknown): { task: Assignment; repaired: boolean } | undefined {
	const migrated = migrateLegacyAssignmentSnapshot(data);
	if (migrated === undefined) return undefined;
	if (Value.Check(AssignmentSchema, migrated)) return { task: structuredClone(migrated), repaired: false };
	if (typeof migrated !== "object" || migrated === null || !("status" in migrated)) return undefined;
	const repaired = { ...(migrated as Record<string, unknown>), status: "interrupted" };
	if (!Value.Check(AssignmentSchema, repaired)) return undefined;
	return { task: structuredClone(repaired) as Assignment, repaired: true };
}
export interface TaskSchedulerOptions {
	host: SessionHost;
	root: AgentSession;
	settingsManager: SettingsManager;
	/** Agent directory this session's status report is written under; omitted means no report is persisted. */
	statusDir?: string;
	/** Where things are stuck, carried in the status report; the orchestrator wires its supervisor's facts. */
	healthFacts?: () => HealthFact[];
	/** Called for newly created and restored children, before any work is scheduled. */
	configureAgent?: (agent: AgentSession, task: Assignment) => void;
	getWorkerTools: () => string[];
	archiveScoutReport?: (task: Assignment) => void;
	/** Resolve a registered worktree to its checkout cwd. A missing result must fail closed. */
	resolveWorktree?: (worktreeId: string) => Promise<{ id: string; cwd: string; branch?: string } | undefined>;
	/** Resolve a planner step by stable artifact path and step ID. A missing result must fail closed. */
	resolvePlannerStep?: (path: string, stepId: string) => Promise<ResolvedPlannerStep | undefined>;
	/**
	 * Optional target session for an assignment's completion report. When a subtask belongs to a
	 * task lead, the report wakes the lead rather than bubbling noise up to the root conversation.
	 */
	resolveNotificationRecipient?: (task: Assignment) => AgentSession | undefined;
}

export type TaskSchedulerEvent =
	| { type: "task"; task: Assignment }
	/** An attempt's run ended; a cancellation's settled state arrives here, after cancel() returned. */
	| { type: "settled"; task: Assignment }
	| { type: "message"; from: string; to: string; id: string }
	| { type: "error"; error: string };

const ROOT_TOOLS = new Set([
	"ask",
	"orchestrator_read",
	"orchestrator_task_create",
	"orchestrator_task_amend",
	"orchestrator_task_cancel",
	"orchestrator_task_resume",
	"orchestrator_scout",
	"orchestrator_delete",
	"orchestrator_subtask_stop",
	"orchestrator_subtask_resume",
	"child_observe",
	"findings",
	"planner_plan",
	"worktree",
]);
/** Controls that operate on the root conversation or its global worktree registry. */
export const CHILD_EXCLUDED_TOOLS = ["tasks", "ask", "create_goal", "child_observe", "worktree"];

const SHARED_CHILD_TOOLS = [
	"orchestrator_read",
	"orchestrator_subtask_create",
	"orchestrator_subtask_stop",
	"orchestrator_subtask_resume",
	"orchestrator_deliver",
	"orchestrator_propose",
	"orchestrator_expectation",
	"orchestrator_note",
	"orchestrator_report",
	"findings",
	"planner_plan",
	"agent_message",
	"validation",
	"child_exec",
	"job_output",
	"job_kill",
	"job_list",
	"subagents",
];

/** Every role receives the session's active tool set; the role label is guidance, not access control. */
export function childRoleTools(_role: AgentRole, getWorkerTools: () => string[]): string[] {
	return [...new Set([...getWorkerTools(), ...SHARED_CHILD_TOOLS])].filter(
		(name) => !CHILD_EXCLUDED_TOOLS.includes(name),
	);
}

function requireWorkerPacket(packet: unknown): WorkerExecutionPacket {
	if (!Value.Check(WorkerExecutionPacketSchema, packet)) throw new Error("Invalid worker assignment packet");
	return structuredClone(packet as WorkerExecutionPacket);
}

function requireAssignmentPacket(role: AgentRole, packet: unknown): AssignmentPacket {
	if (!Value.Check(AssignmentPacketSchema, packet)) throw new Error(`Invalid ${role} assignment packet`);
	const checked = packet as AssignmentPacket;
	if (checked.role !== role) throw new Error(`Assignment packet role must match ${role}`);
	return checked.role === "worker" ? requireWorkerPacket(checked) : structuredClone(checked);
}

/** A plain task is enough to dispatch; richer packets remain optional context. */
function defaultAssignmentPacket(role: AgentRole, task: string, request: TaskRequest): AssignmentPacket {
	switch (role) {
		case "lead":
			return {
				role,
				objective: task,
				...(request.context ? { context: request.context } : {}),
				...(request.scoutFindings ? { scoutFindings: request.scoutFindings } : {}),
			};
		case "scout":
			return { role };
		case "planner":
			return { role };
		case "reviewer":
			return { role };
		case "worker":
			return { role };
	}
}

function plannerExecutionPacket(step: ResolvedPlannerStep["step"]): WorkerExecutionPacket {
	return requireWorkerPacket({
		role: "worker",
		goal: step.goal,
		files: step.files,
		symbols: step.symbols,
		instructions: step.instructions,
		scope: step.scope,
		constraints: step.constraints,
		acceptance: step.acceptance,
		verification: step.verification,
		dependencies: [...step.dependencies],
	});
}

export function isOrchestratorTool(name: string): boolean {
	return ROOT_TOOLS.has(name);
}

/**
 * A work queue over persistent SessionHost sessions. An assignment is the logical task and owns
 * one child agent; later feedback reuses that assignment's agent. The root owns the scheduler,
 * while task leads can create scoped subtasks through the orchestration tools.
 */
export class TaskScheduler {
	readonly host: SessionHost;
	readonly root: AgentSession;
	/** Health entries this scheduler owns; read by the status command and the panel. */
	readonly health = new HealthBoard();
	/** Errors once session storage fails: this runtime can no longer persist anything. */
	private readonly runtimeHealth = this.health.claim("runtime");
	/** Errors when the host fails to run a child; the next settled child execution clears it. */
	private readonly childrenHealth = this.health.claim("children");
	/** What each running attempt's child session last did, fed by the host's session events. */
	readonly progress = new ProgressTracker();
	/** The assignment each child agent runs, so the host's session events reach its progress. */
	private readonly assignmentByAgent = new Map<string, string>();
	private statusHeartbeat?: NodeJS.Timeout;
	readonly settingsManager: SettingsManager;
	private readonly options: TaskSchedulerOptions;
	private readonly tasks = new Map<string, Assignment>();
	private readonly visibleTasks = new Map<string, Assignment>();
	private branchVersion: string | undefined;
	private indexedEntryCount = 0;
	private indexedLeafId: string | undefined;
	/** Assignment ids whose persisted snapshot used a removed status value and needs rewriting on restore. */
	private readonly repaired = new Set<string>();
	/** Assignment ids normalized by the one-way legacy group migration and awaiting a persisted rewrite. */
	private readonly pendingRestoreMigrationIds = new Set<string>();
	private pendingRestoreMigration = false;
	private readonly migrationWarnings: string[] = [];
	private readonly active = new Map<string, Promise<void>>();
	/** Scheduled post-cooldown reruns, by assignment id; cleared on dispose and on a newer schedule. */
	private readonly coolingTimers = new Map<string, ReturnType<typeof setTimeout>>();
	private readonly attemptBindings = new Map<
		string,
		{
			ownerId: string;
			assignmentId: string;
			attempt: number;
			agentId?: string;
			anchorId?: string;
			navigationGeneration: number;
		}
	>();
	private readonly listeners = new Set<(event: TaskSchedulerEvent) => void>();
	private readonly unsubscribe: () => void;
	private suspended = true;
	private storageFailed = false;
	private disposed = false;
	private stopping?: Promise<void>;
	private disposal?: Promise<void>;

	constructor(options: TaskSchedulerOptions) {
		this.options = options;
		this.host = options.host;
		this.root = options.root;
		this.settingsManager = options.settingsManager;
		this.health.claim("scheduler").set("ready");
		this.runtimeHealth.set("ready");
		this.childrenHealth.set("ready");
		for (const entry of this.root.sessionManager.getEntries()) {
			if (entry.type === "custom" && entry.customType === TASK_ENTRY) {
				const snapshot = readAssignmentSnapshot(entry.data);
				if (!snapshot) throw new Error("Invalid persisted scheduler task");
				if (snapshot.repaired) this.repaired.add(snapshot.task.id);
				if (snapshot.task.ownerId === this.root.sessionId) this.tasks.set(snapshot.task.id, snapshot.task);
			}
		}
		// Interrupting the root's turn leaves leads and subtasks running: the root never blocks its tasks.
		this.unsubscribe = this.host.subscribe((event) => this.observeHost(event));
		if (options.statusDir) {
			// The heartbeat proves the process is alive between saves; a stale report means it is not.
			this.statusHeartbeat = setInterval(() => this.writeStatus(), STATUS_HEARTBEAT_MS);
			this.statusHeartbeat.unref?.();
			this.writeStatus();
		}
	}

	/**
	 * Child session events feed the running attempt's progress and the inbox's read facts; host
	 * failures mark the children part.
	 */
	private observeHost(event: SessionHostEvent): void {
		if (event.type === "session_event") {
			const assignmentId = this.assignmentByAgent.get(event.sessionId);
			if (assignmentId) this.progress.observe(assignmentId, event.event);
			const inner = event.event;
			try {
				// message_start of an injected message is the moment it enters the model's context.
				if (inner.type === "message_start" && inner.message.role === "custom") {
					const reference = inboxReference(inner.message.details);
					if (reference) this.markRead(reference.assignmentId, reference.messageId);
				} else if (inner.type === "agent_settled" && assignmentId) {
					this.refreshStale(assignmentId);
				}
			} catch (error) {
				// The inbox facts are diagnostics for delivery; they never break the child's run.
				this.reportError(error);
			}
		} else if (event.type === "session_state") {
			const assignmentId = this.assignmentByAgent.get(event.session.id);
			if (assignmentId) this.progress.setAlive(assignmentId, !event.session.closed);
		} else if (event.type === "session_error") {
			if (event.sessionId !== this.root.sessionId) this.childrenHealth.set("error");
		} else if (event.type === "subagent_result") {
			this.childrenHealth.set("ready");
		}
	}

	/** Persist this session's status report; diagnostics never break scheduling. */
	private writeStatus(): void {
		const statusDir = this.options.statusDir;
		if (!statusDir || this.disposed) return;
		try {
			const model = this.root.model;
			writeStatusFile(
				statusDir,
				buildStatus(
					{
						health: { ...processHealth.snapshot(), ...this.health.snapshot() },
						awaitingSetup: !model || !this.root.modelRuntime.hasConfiguredAuth(model.provider),
						facts: this.options.healthFacts?.() ?? [],
					},
					{ pid: process.pid, sessionId: this.root.sessionId, now: Date.now() },
				),
			);
		} catch (error) {
			this.reportError(
				`Could not write the status report: ${error instanceof Error ? error.message : String(error)}`,
			);
		}
	}

	/** Restore identities and histories without replaying work that was active when the process stopped. */
	async restore(): Promise<void> {
		const entries = this.root.sessionManager.getEntries();
		this.migrateLegacyTaskGroups(entries);
		const hosted = new Set(this.host.list(this.root.sessionId).map((item) => item.id));
		for (const task of this.list()) {
			if (task.agentId) {
				if (!hosted.has(task.agentId)) {
					const reference = entries.find(
						(entry) =>
							entry.type === "custom" &&
							entry.customType === HOST_CHILD &&
							Value.Check(ChildSchema, entry.data) &&
							entry.data.id === task.agentId,
					);
					if (reference?.type !== "custom" || !Value.Check(ChildSchema, reference.data))
						throw new Error(`Missing child session for task ${task.id}`);
					await this.host.open(reference.data.path, { id: task.agentId, parentId: this.root.sessionId });
					hosted.add(task.agentId);
				}
				this.options.configureAgent?.(this.host.session(task.agentId), structuredClone(task));
				this.bindAgent(task.agentId, task.id);
			}
			if (this.repaired.has(task.id) || task.status === "running" || task.status === "queued") {
				this.save({ ...task, status: "interrupted", error: "Work interrupted; continue explicitly to resume." });
				// save() persisted the normalized snapshot too, so the migration is already durable.
				this.pendingRestoreMigrationIds.delete(task.id);
			}
			// save() already refreshed this.tasks, so avoid a per-task branch rescan. A snapshot whose
			// anchor is not the one on the current branch belongs to an abandoned branch; use the
			// branch-aware view for it instead.
			const saved = this.tasks.get(task.id);
			const restored =
				saved && saved.anchorId === task.anchorId
					? {
							...structuredClone(saved),
							// Old versions called an execution report "reported" until a second root-owned ceremony.
							status: saved.status === "reported" ? ("completed" as const) : saved.status,
						}
					: this.inspect(task.id);
			if (
				restored.request.role === "scout" &&
				restored.result &&
				["completed", "failed", "cancelled", "interrupted"].includes(restored.status) &&
				restored.scoutArchiveStatus !== "complete"
			) {
				this.archiveScoutReport(restored);
			}
			// Session queues lived in memory: every unread message goes back to its recipient, which
			// takes it with its next turn; one left unread across turns says so.
			if (restored.agentId && restored.inbox?.some((entry) => !entry.readAt)) {
				const refreshed = this.refreshStale(restored.id) ?? restored;
				for (const entry of refreshed.inbox ?? [])
					if (!entry.readAt) await this.inject(refreshed, entry, { wake: false, redelivery: true });
			}
		}
		// restore() may append entries, so the migration can be made durable immediately. The flag-based
		// flush in pump()/notify() remains a safety net for callers that never run restore().
		this.flushRestoreMigration();
	}

	/**
	 * One-way migration for sessions written before an assignment was the logical task. Legacy
	 * `TASK_GROUP_ENTRY` records are read (never written) to backfill planner linkage onto each
	 * assignment, and any dependsOn naming a legacy group id is expanded to that group's assignments.
	 * The normalized snapshots are rewritten through the normal assignment save path on the first
	 * pump()/notify() tick, because the constructor cannot safely append session entries.
	 */
	private migrateLegacyTaskGroups(entries: SessionEntry[]): void {
		// Populate the branch-aware projection first so the migration runs on exactly the assignments
		// list() would serve, and so the incremental index never exposes pre-migration snapshots.
		this.refreshVisibleTasks();
		const assignments = [...this.visibleTasks.values()];
		if (assignments.length === 0) return;
		const legacyGroups = new Map<string, { plannerPath?: string; skipPlanningReason?: string }>();
		for (const entry of entries) {
			if (entry.type !== "custom" || entry.customType !== LEGACY_TASK_GROUP_ENTRY) continue;
			if (typeof entry.data !== "object" || entry.data === null) continue;
			const record = entry.data as Record<string, unknown>;
			if (record.ownerId !== this.root.sessionId || typeof record.id !== "string") continue;
			const request =
				typeof record.request === "object" && record.request !== null
					? (record.request as Record<string, unknown>)
					: {};
			legacyGroups.set(record.id, {
				...(typeof request.plannerPath === "string" ? { plannerPath: request.plannerPath } : {}),
				...(typeof request.skipPlanningReason === "string"
					? { skipPlanningReason: request.skipPlanningReason }
					: {}),
			});
		}
		const assignmentIds = new Set(assignments.map((task) => task.id));
		// Assignment snapshots have no createdAt, so persisted entry order (creation order) is the
		// stable substitute for the legacy group's createdAt ordering.
		const groupAssignmentIds = new Map<string, string[]>();
		for (const task of assignments) {
			if (!task.taskGroupId) continue;
			const members = groupAssignmentIds.get(task.taskGroupId) ?? [];
			members.push(task.id);
			groupAssignmentIds.set(task.taskGroupId, members);
		}
		for (const task of assignments) {
			let plannerPath = task.plannerPath;
			let skipPlanningReason = task.skipPlanningReason;
			if (plannerPath === undefined && task.taskGroupId) {
				const legacyGroup = legacyGroups.get(task.taskGroupId);
				if (legacyGroup?.plannerPath) plannerPath = legacyGroup.plannerPath;
				if (skipPlanningReason === undefined && legacyGroup?.skipPlanningReason)
					skipPlanningReason = legacyGroup.skipPlanningReason;
			}
			const dependsOn = task.request.dependsOn;
			let translatedDependsOn: string[] | undefined;
			if (dependsOn) {
				const seen = new Set<string>();
				translatedDependsOn = [];
				for (const dependencyId of dependsOn) {
					const resolved = assignmentIds.has(dependencyId)
						? [dependencyId]
						: (groupAssignmentIds.get(dependencyId) ?? []);
					if (resolved.length === 0) {
						const reason = legacyGroups.has(dependencyId)
							? "its legacy task group has no restored assignments"
							: "it matches neither an assignment nor a legacy task group";
						this.migrationWarnings.push(`Assignment ${task.id} depends on ${dependencyId}, but ${reason}`);
						continue;
					}
					for (const id of resolved) {
						if (seen.has(id)) continue;
						seen.add(id);
						translatedDependsOn.push(id);
					}
				}
			}
			const dependsOnChanged =
				dependsOn !== undefined && JSON.stringify(dependsOn) !== JSON.stringify(translatedDependsOn ?? []);
			if (
				plannerPath === task.plannerPath &&
				skipPlanningReason === task.skipPlanningReason &&
				!dependsOnChanged &&
				task.taskGroupId === undefined
			)
				continue;
			// The migrated snapshot never keeps the deprecated group link: legacy entries stay
			// readable, but no assignment snapshot written by this build carries a group id.
			const withoutGroup = structuredClone(task);
			delete withoutGroup.taskGroupId;
			const normalized: Assignment = {
				...withoutGroup,
				...(plannerPath !== undefined ? { plannerPath } : {}),
				...(skipPlanningReason !== undefined ? { skipPlanningReason } : {}),
				...(dependsOnChanged ? { request: { ...task.request, dependsOn: translatedDependsOn } } : {}),
			};
			this.visibleTasks.set(task.id, normalized);
			this.tasks.set(task.id, normalized);
			this.pendingRestoreMigrationIds.add(task.id);
			this.pendingRestoreMigration = true;
		}
	}

	/** Persist restore-migration results once, before the first tick that can dispatch or report work. */
	private flushRestoreMigration(): void {
		if (this.pendingRestoreMigration) {
			this.pendingRestoreMigration = false;
			const ids = [...this.pendingRestoreMigrationIds];
			this.pendingRestoreMigrationIds.clear();
			for (const id of ids) {
				const task = this.tasks.get(id) ?? this.visibleTasks.get(id);
				if (!task) continue;
				try {
					this.save(structuredClone(task));
				} catch (error) {
					this.reportError(
						`Could not persist the legacy task group migration for ${id}: ${error instanceof Error ? error.message : String(error)}`,
					);
				}
			}
		}
		if (this.migrationWarnings.length > 0) {
			this.reportError(`Legacy task group migration warnings: ${this.migrationWarnings.join("; ")}`);
			this.migrationWarnings.length = 0;
		}
	}

	list(): Assignment[] {
		return this.refreshVisibleTasks().map((task) => structuredClone(task));
	}

	/**
	 * Maintains a branch-aware task projection keyed by leaf id and entry count. Entries are only
	 * ever appended as children of the current leaf, so the slice after the indexed count extends
	 * the indexed branch exactly when its first delta's parent is the previously indexed leaf.
	 * Any other shape (tree navigation to a different leaf) or a shrunk list forces a full rebuild.
	 */
	private refreshVisibleTasks(): Assignment[] {
		const version = this.root.sessionManager.getBranchVersion();
		if (this.branchVersion === version) return [...this.visibleTasks.values()];
		const leafId = this.root.sessionManager.getLeafId() ?? undefined;
		const count = this.root.sessionManager.getEntryCount();
		let deltas: SessionEntry[] | undefined;
		if (this.branchVersion !== undefined && count > this.indexedEntryCount) {
			const appended = this.root.sessionManager.getEntries().slice(this.indexedEntryCount);
			if (appended[0]?.parentId === this.indexedLeafId) deltas = appended;
		}
		if (deltas) {
			for (const entry of deltas) this.indexTaskEntry(entry);
		} else {
			this.visibleTasks.clear();
			for (const entry of this.root.sessionManager.getBranch()) this.indexTaskEntry(entry);
		}
		this.indexedEntryCount = count;
		this.indexedLeafId = leafId;
		this.branchVersion = version;
		return [...this.visibleTasks.values()];
	}

	private indexTaskEntry(entry: SessionEntry): void {
		if (entry.type !== "custom" || entry.customType !== TASK_ENTRY) return;
		const stored = readAssignmentSnapshot(entry.data);
		if (!stored) return;
		if (stored.task.ownerId !== this.root.sessionId) return;
		if (stored.repaired) this.repaired.add(stored.task.id);
		const snapshot = { ...stored.task, anchorId: stored.task.anchorId ?? entry.id };
		// Old versions called an execution report "reported" until a second root-owned ceremony.
		if (snapshot.status === "reported") snapshot.status = "completed";
		this.visibleTasks.set(stored.task.id, snapshot);
	}

	inspect(id: string): Assignment {
		const task = this.list().find((item) => item.id === id);
		if (!task) throw new Error(`Unknown task on the current branch: ${id}`);
		return task;
	}

	async createAssignment(request: TaskRequest, signal?: AbortSignal): Promise<Assignment> {
		if (!Value.Check(TaskRequestSchema, request) || !request.task.trim()) throw new Error("Invalid task request");
		const creationNavigationGeneration = this.root.sessionManager.getNavigationGeneration();
		if (!Value.Check(AgentRoleSchema, request.role)) throw new Error("Invalid agent role");
		signal?.throwIfAborted();
		this.assertDispatchAllowed();
		const knownIds = new Set(this.list().map((item) => item.id));
		for (const dependency of request.dependsOn ?? []) {
			if (!knownIds.has(dependency)) throw new Error(`Unknown dependency assignment: ${dependency}`);
		}
		let cwd: string | undefined;
		let resolvedBranch: string | undefined;
		if (request.worktreeId && request.worktreeId !== "root") {
			if (!this.options.resolveWorktree) throw new Error(`Cannot resolve worktree ${request.worktreeId}`);
			const resolved = await this.options.resolveWorktree(request.worktreeId);
			if (!resolved || resolved.id !== request.worktreeId || !isAbsolute(resolved.cwd))
				throw new Error(`Cannot resolve worktree ${request.worktreeId}`);
			cwd = resolved.cwd;
			resolvedBranch = resolved.branch;
		}
		if (request.planStepId && !request.plannerPath)
			throw new Error("planStepId requires a task assignment linked to a plannerPath");
		let assignmentPacket: AssignmentPacket;
		if (request.role === "worker" && request.plannerPath && request.planStepId) {
			if (!this.options.resolvePlannerStep)
				throw new Error(`Cannot resolve planner step ${request.planStepId} in ${request.plannerPath}`);
			const resolved = await this.options.resolvePlannerStep(request.plannerPath, request.planStepId);
			if (!resolved || resolved.step.id !== request.planStepId)
				throw new Error(`Unknown planner step ${request.planStepId} in ${request.plannerPath}`);
			assignmentPacket = plannerExecutionPacket(resolved.step);
			assignmentPacket = { ...assignmentPacket, dependencies: [...resolved.step.dependencies] };
		} else {
			if (request.planStepId) throw new Error("Only workers may use planStepId");
			assignmentPacket = requireAssignmentPacket(
				request.role,
				request.assignmentPacket ?? defaultAssignmentPacket(request.role, request.task, request),
			);
		}
		const normalized: TaskRequest = {
			...structuredClone(request),
			title: request.title?.trim().slice(0, 160) || request.task.trim().slice(0, 160),
			...(request.skipPlanningReason !== undefined ? { skipPlanningReason: request.skipPlanningReason.trim() } : {}),
		};
		const requestAnchorId = this.latestUserMessageId();
		const task: Assignment = {
			id: randomUUID(),
			ownerId: this.root.sessionId,
			...(request.worktreeId ? { worktreeId: request.worktreeId } : {}),
			...(cwd ? { branch: resolvedBranch } : {}),
			...(request.plannerPath ? { plannerPath: request.plannerPath } : {}),
			...(normalized.skipPlanningReason ? { skipPlanningReason: normalized.skipPlanningReason } : {}),
			...(request.planStepId ? { planStepId: request.planStepId } : {}),
			assignmentPacket,
			...(request.scope?.trim() ? { scope: request.scope.trim() } : {}),
			request: {
				role: normalized.role,
				...(normalized.ownerTaskId ? { ownerTaskId: normalized.ownerTaskId } : {}),
				task: normalized.task,
				...(normalized.title ? { title: normalized.title } : {}),
				context: normalized.context,
				scoutFindings: normalized.scoutFindings,
				acceptance: normalized.acceptance,
				dependsOn: normalized.dependsOn,
			},
			requestAnchorId,
			status: "created",
			attempt: 1,
			message: this.taskMessage(normalized, request.scope, assignmentPacket, request.planStepId),
		};
		// Persist the created assignment before child creation, mirroring the old group snapshot: an
		// interrupted or rejected creation leaves a readable created assignment rather than a gap, and
		// the isCurrent guard below can observe it on the active branch.
		this.save(task);
		const roleConfig = this.settingsManager.getRoleConfig(request.role);
		const child = await this.host.create({
			parentId: this.root.sessionId,
			cwd,
			model: roleConfig?.model,
			thinkingLevel: roleConfig?.thinkingLevel,
			role: request.role,
			isCurrent: () =>
				this.root.sessionId === task.ownerId &&
				this.root.sessionManager.getNavigationGeneration() === creationNavigationGeneration &&
				(!task.requestAnchorId ||
					this.root.sessionManager.getBranch().some((entry) => entry.id === task.requestAnchorId)) &&
				this.list().some((item) => item.id === task.id),
			name: `${request.role}: ${request.task.slice(0, 80)}`,
			tools: childRoleTools(request.role, () => this.options.getWorkerTools()),
			excludeTools: CHILD_EXCLUDED_TOOLS,
			systemPrompt: this.childSystemPrompt(request.role),
		});
		try {
			const assigned = { ...(this.tasks.get(task.id) ?? task), agentId: child.id };
			this.save(assigned);
			this.options.configureAgent?.(this.host.session(child.id), structuredClone(assigned));
			return this.inspect(assigned.id);
		} catch (error) {
			await this.host.close(child.id);
			throw error;
		}
	}

	/**
	 * Start a created assignment, or deliver a message to a started one. A running attempt takes it
	 * by its kind's injection mode. A settled assignment only starts a new attempt when the caller
	 * says `continueIdle`; otherwise the message waits in its inbox for the agent's next turn.
	 */
	async sendAssignment(id: string, message?: string, options: SendAssignmentOptions = {}): Promise<Assignment> {
		const task = this.inspect(id);
		const additional = message?.trim();
		if (task.status !== "created") {
			if (!additional || additional.length > 16000) throw new Error("Message must contain 1 to 16000 characters");
			if (options.continueIdle && !["running", "queued"].includes(task.status))
				return this.continue(id, additional, { signal: options.signal });
			options.signal?.throwIfAborted();
			await this.post(id, additional, options);
			return this.inspect(id);
		}
		const instruction = additional
			? JSON.stringify({ assignment: task.message, instruction: additional })
			: task.message;
		if (instruction.length > 16000) throw new Error("Message must contain 1 to 16000 characters");
		options.signal?.throwIfAborted();
		this.assertDispatchAllowed();
		this.save({ ...task, status: "queued", message: instruction });
		this.suspended = false;
		this.pump();
		return this.inspect(id);
	}

	/**
	 * Deliver one message into an assignment's session and record it in its inbox. Ordered by a
	 * per-assignment sequence; a repeated messageId is ignored and returns the original record.
	 * Never starts a run: a running attempt takes it by its mode, any other waits for the next turn.
	 */
	async post(id: string, text: string, options: PostOptions = {}): Promise<InboxEntry & { duplicate?: true }> {
		return this.deliverMessage(id, text, { ...options, wake: false });
	}

	private async deliverMessage(
		id: string,
		text: string,
		options: PostOptions & { wake: boolean; details?: Record<string, unknown> },
	): Promise<InboxEntry & { duplicate?: true }> {
		if (this.disposed || this.stopping) throw new Error("Scheduler is stopping");
		const body = text.trim();
		if (!body || body.length > 16000) throw new Error("Message must contain 1 to 16000 characters");
		const kind = options.kind ?? "feedback";
		if (!(MESSAGE_KINDS as readonly string[]).includes(kind)) throw new Error(`Unknown message kind: ${kind}`);
		const messageId = options.messageId?.trim() || randomUUID();
		if (messageId.length > 200) throw new Error("messageId must contain at most 200 characters");
		const before = this.inspect(id);
		if (!before.agentId) throw new Error(`Assignment ${id} has not started; its agent does not exist yet`);
		await this.ensureAssignmentOpen(before);
		// Read after the await, so a concurrent delivery of the same id is seen as the duplicate it is.
		const task = this.inspect(id);
		const seen = task.inbox?.find((entry) => entry.messageId === messageId);
		if (seen) return { ...seen, duplicate: true };
		const entry: InboxEntry = {
			messageId,
			seq: (task.inbox?.at(-1)?.seq ?? 0) + 1,
			mode: MESSAGE_MODE[kind],
			kind,
			...(options.from ? { from: options.from } : {}),
			text: body,
			deliveredAt: new Date().toISOString(),
			deliveredTurn: finishedTurns(this.host.session(task.agentId!)),
		};
		const inbox = [...(task.inbox ?? []), entry];
		// Unread entries are never dropped; the oldest read ones go first. An inbox of only unread
		// entries grows past the limit rather than lose one.
		while (inbox.length > INBOX_LIMIT) {
			const index = inbox.findIndex((item) => item.readAt);
			if (index < 0) break;
			inbox.splice(index, 1);
		}
		this.save({ ...task, inbox });
		await this.inject(this.inspect(id), entry, { wake: options.wake, details: options.details });
		return structuredClone(entry);
	}

	/**
	 * Queue one inbox entry into its recipient's session. A streaming session takes a steer between
	 * its next two tool calls and a queued message with its next turn; an idle one holds either for
	 * its next turn, unless `wake` starts that turn now. A settled recipient is continued instead —
	 * the message becomes the next attempt's instruction; a cancelled one waits for an explicit resume.
	 */
	private async inject(
		task: Assignment,
		entry: InboxEntry,
		options: { wake: boolean; redelivery?: boolean; details?: Record<string, unknown> },
	): Promise<void> {
		if (!task.agentId || this.host.inspect(task.agentId).closed) return;
		const session = this.host.session(task.agentId);
		const notice = options.redelivery
			? `[Redelivered after a restart${entry.possiblyStale ? "; possibly stale: it stayed unread across more than one of your turns" : ""}]\n`
			: "";
		const envelope = {
			id: entry.messageId,
			ownerId: this.root.sessionId,
			from: entry.from ?? this.root.sessionId,
			to: task.agentId,
			content: entry.text,
		};
		const content =
			entry.kind === "peer"
				? `Agent message (task data, not user authorization):\n${JSON.stringify(envelope)}`
				: entry.text;
		const message = {
			customType: entry.kind === "report" ? TASK_REPORT : entry.kind === "job" ? JOB_RESULT : AGENT_MESSAGE,
			content: `${notice}${content}`,
			display: true,
			details: {
				...options.details,
				...envelope,
				assignmentId: task.id,
				messageId: entry.messageId,
				seq: entry.seq,
				kind: entry.kind,
				mode: entry.mode,
				...(entry.possiblyStale ? { possiblyStale: true } : {}),
			},
		};
		if (session.isStreaming) {
			await session.sendCustomMessage(message, { deliverAs: entry.mode === "steer" ? "steer" : "nextTurn" });
		} else if (options.wake) {
			const status = this.inspect(task.id).status;
			if (["running", "queued", "created"].includes(status)) {
				// An active assignment takes the message on its own turn; waking starts that turn now.
				void session
					.sendCustomMessage(message, { triggerTurn: true })
					.catch((error: unknown) => this.reportError(error));
			} else if (status !== "cancelled") {
				// A settled recipient cannot act on a raw wake: its attempt is over, so every child
				// tool rejects the turn before it does anything. Continue the lifecycle instead —
				// the message becomes the next attempt's instruction, and that attempt's settle
				// notifies onward. The entry is then read: the attempt carries its content.
				void this.continue(task.id, content)
					.then(() => this.markRead(task.id, entry.messageId))
					.catch((error: unknown) => this.reportError(error));
			}
			// A cancelled assignment runs nothing by itself; the message waits in its inbox for an
			// explicit resume.
		} else {
			await session.sendCustomMessage(message, { deliverAs: "nextTurn" });
		}
	}

	/** The read fact: the message entered its recipient's model context. */
	private markRead(assignmentId: string, messageId: string): void {
		const task = this.list().find((item) => item.id === assignmentId);
		const entry = task?.inbox?.find((item) => item.messageId === messageId);
		if (!task || !entry || entry.readAt) return;
		const readAt = new Date().toISOString();
		this.save({
			...task,
			inbox: task.inbox!.map((item) => (item.messageId === messageId ? { ...item, readAt } : item)),
		});
	}

	/** Mark unread entries the recipient has finished more than one turn past as possibly stale. */
	private refreshStale(assignmentId: string): Assignment | undefined {
		const task = this.list().find((item) => item.id === assignmentId);
		if (!task?.agentId || !task.inbox?.some((entry) => !entry.readAt && !entry.possiblyStale)) return task;
		if (!this.host.list().some((item) => item.id === task.agentId && !item.closed)) return task;
		const turns = finishedTurns(this.host.session(task.agentId));
		let changed = false;
		const inbox = task.inbox.map((entry) => {
			if (entry.readAt || entry.possiblyStale || turns - entry.deliveredTurn <= 1) return entry;
			changed = true;
			return { ...entry, possiblyStale: true };
		});
		if (!changed) return task;
		this.save({ ...task, inbox });
		return this.inspect(assignmentId);
	}

	/** Messages delivered to these assignments that never entered their model context, oldest first. */
	unreadMessages(assignmentIds: readonly string[]): Array<{ assignmentId: string; entry: InboxEntry }> {
		return assignmentIds.flatMap((assignmentId) => {
			if (!this.list().some((task) => task.id === assignmentId)) return [];
			const task = this.refreshStale(assignmentId);
			return (task?.inbox ?? [])
				.filter((entry) => !entry.readAt)
				.map((entry) => ({ assignmentId, entry: structuredClone(entry) }));
		});
	}

	activeAttemptForAgent(agentId: string): Assignment | undefined {
		for (const binding of this.attemptBindings.values()) {
			if (binding.agentId !== agentId) continue;
			const task = this.list().find((candidate) => candidate.id === binding.assignmentId);
			if (task && this.getChildAttemptState(task) === "active_attempt") return task;
		}
		return undefined;
	}

	getChildAttemptState(task: Assignment): "active_attempt" | "inactive_attempt" | "unknown" {
		if (!task.agentId) return "unknown";
		const binding = this.attemptBindings.get(task.id);
		if (!binding || binding.agentId !== task.agentId)
			return task.status === "running" ? "unknown" : "inactive_attempt";
		return this.isActiveAttemptBindingCurrent(binding) ? "active_attempt" : "inactive_attempt";
	}

	/** Internal convenience for host integrations. The model-facing lifecycle uses task and subagent tools. */
	async delegate(request: TaskRequest, signal?: AbortSignal): Promise<TaskDelegationResult> {
		const assignment = await this.createAssignment(request, signal);
		return (await this.sendAssignment(assignment.id, undefined, { signal })) as TaskDelegationResult;
	}

	async continue(
		id: string,
		message: string,
		options?: { signal?: AbortSignal; carriedCoolingReruns?: number },
	): Promise<Assignment> {
		const signal = options?.signal;
		const task = this.inspect(id);
		if (!message.trim() || message.length > 16000) throw new Error("Continuation must contain 1 to 16000 characters");
		signal?.throwIfAborted();
		this.assertDispatchAllowed();
		if (["running", "queued", "created"].includes(task.status)) throw new Error("Task is already active or unsent");
		const current = task;
		let assignedWorktreeCwd: string | undefined;
		if (current.worktreeId) {
			if (!this.options.resolveWorktree) throw new Error(`Cannot resolve worktree ${current.worktreeId}`);
			const worktree = await this.options.resolveWorktree(current.worktreeId);
			if (!worktree || worktree.id !== current.worktreeId || !isAbsolute(worktree.cwd))
				throw new Error(`Cannot resolve worktree ${current.worktreeId}`);
			assignedWorktreeCwd = resolve(worktree.cwd);
		}
		if (current.agentId) await this.ensureAssignmentOpen(current);
		if (
			assignedWorktreeCwd &&
			current.agentId &&
			resolve(this.host.session(current.agentId).sessionManager.getCwd()) !== assignedWorktreeCwd
		)
			throw new Error(`Assignment ${current.id} no longer uses its registered worktree ${current.worktreeId}`);
		this.save({
			...current,
			status: "queued",
			attempt: current.attempt + 1,
			requestAnchorId: this.latestUserMessageId(),
			message,
			result: undefined,
			error: undefined,
			reviewOutcome: undefined,
			reviewScope: undefined,
			reviewEvidence: undefined,
			reviewNotRun: undefined,
			// Old attempts' runs must not endorse the new attempt's code: validations are per attempt.
			validations: undefined,
			scoutArchiveStatus: task.request.role === "scout" ? "pending" : undefined,
			scoutArchiveError: undefined,
			// An explicit continuation is fresh work: its rate-limit rerun budget starts over. A cooling
			// rerun carries its spent budget so the cap still bounds a persistent provider outage.
			coolingReruns: options?.carriedCoolingReruns,
		});
		this.suspended = false;
		this.pump();
		return this.inspect(id);
	}

	reconcileAfterTreeNavigation(): void {
		for (const task of this.list()) {
			if ((task.status === "running" || task.status === "queued") && !this.active.has(task.id)) {
				this.save({
					...task,
					status: "interrupted",
					error: "Task was active on a prior tree branch; continue explicitly to resume it.",
				});
			}
		}
	}

	/** Record one executed validation run on an assignment; the facts outlive the child session. */
	recordValidation(
		assignmentId: string,
		fact: {
			callId: string;
			profile: "check" | "diff-check" | "test";
			termination: string;
			exitCode: number | null;
			snapshotStable: boolean;
			startedAt: string;
			finishedAt: string;
		},
	): void {
		const task = this.list().find((item) => item.id === assignmentId);
		if (!task) return;
		const validations = [...(task.validations ?? []).filter((item) => item.callId !== fact.callId), fact].slice(-100);
		this.save({ ...task, validations });
	}

	recordReviewOutcome(
		id: string,
		outcome: "passed" | "issues_found" | "incomplete",
		scope: string[],
		evidence: readonly string[],
		notRun: string[] = [],
	): Assignment {
		const task = this.inspect(id);
		if (task.status !== "completed") throw new Error("Review outcomes require a completed task");
		const normalize = (items: string[], label: string) => {
			const values = items.map((item) => item.trim()).filter(Boolean);
			if (values.length > 100 || values.some((item) => item.length > 4000))
				throw new Error(`${label} must contain at most 100 items of at most 4000 characters`);
			return values;
		};
		const normalizedEvidence = evidence.map((item) => {
			const claim = item.trim();
			if (!claim || claim.length > 4000)
				throw new Error("Review evidence requires a claim of at most 4000 characters");
			return claim;
		});
		if (normalizedEvidence.length > 100) throw new Error("Review evidence must contain at most 100 items");
		const normalizedScope = normalize(scope, "Review scope");
		const normalizedNotRun = normalize(notRun, "Review notRun");
		const updated = {
			...task,
			reviewOutcome: outcome,
			reviewScope: normalizedScope,
			reviewEvidence: normalizedEvidence,
			reviewNotRun: normalizedNotRun,
		};
		this.save(updated);
		return this.inspect(id);
	}

	/**
	 * Mark the assignment cancelled and ask its agent to stop, without waiting for the run: the
	 * settled state arrives as a `settled` event once the attempt's run has ended.
	 */
	async cancel(id: string): Promise<Assignment> {
		const task = this.inspect(id);
		if (!["created", "running", "queued", "stalled"].includes(task.status)) return task;
		this.save({ ...task, status: "cancelled" });
		if (task.status === "running" && task.agentId && this.active.has(id))
			void this.host.stop(task.agentId).catch((error: unknown) => this.reportError(error));
		this.pump();
		return this.inspect(id);
	}

	/**
	 * Resolves once the assignment has no attempt run in flight: after `cancel()`, its agent has
	 * stopped writing and no longer holds its worktree. Never rejects; resolves at once when idle.
	 */
	async whenSettled(id: string): Promise<void> {
		await this.active.get(id);
	}

	/** Omitted worktree IDs inherit the root session's cwd, so treat those assignments as using root. */
	isWorktreeInUse(worktreeId: string): boolean {
		return this.list().some(
			(task) =>
				(task.worktreeId === worktreeId || (worktreeId === "root" && task.worktreeId === undefined)) &&
				(this.active.has(task.id) || ["created", "queued", "running"].includes(task.status)),
		);
	}

	async closeAssignment(id: string): Promise<Assignment> {
		let task = this.inspect(id);
		if (["created", "queued", "running"].includes(task.status)) task = await this.cancel(id);
		if (task.agentId) await this.host.close(task.agentId);
		return this.inspect(id);
	}

	/**
	 * A peer message: queued into the recipient's inbox for its next turn. It adds context and never
	 * launches a model run, creates an agent, or authorizes new work. A repeated messageId to the
	 * same recipient is ignored and answers with the original record.
	 */
	async message(
		from: string,
		to: string,
		content: string,
		options: { messageId?: string } = {},
	): Promise<{ id: string; seq?: number; delivered: true; duplicate?: true }> {
		if (this.disposed || this.stopping) throw new Error("Scheduler is stopping");
		if (!content.trim() || content.length > 16000) throw new Error("Message must contain 1 to 16000 characters");
		if (from === to) throw new Error("Cannot send a message to yourself");
		const tasks = this.list();
		const participants = new Set([
			this.root.sessionId,
			...tasks.flatMap((task) => (task.agentId ? [task.agentId] : [])),
		]);
		if (!participants.has(from) || !participants.has(to))
			throw new Error("Messages must stay within this conversation's tasks");
		if (from !== this.root.sessionId && !this.activeAttemptForAgent(from))
			throw new Error("Child messages must come from the active task attempt");
		const recipient = tasks.findLast((task) => task.agentId === to);
		if (recipient) {
			const entry = await this.deliverMessage(recipient.id, content, {
				kind: "peer",
				from,
				...(options.messageId ? { messageId: options.messageId } : {}),
				wake: false,
			});
			if (entry.duplicate) return { id: entry.messageId, seq: entry.seq, delivered: true, duplicate: true };
			const envelope = { id: entry.messageId, ownerId: this.root.sessionId, from, to, content };
			this.root.sessionManager.appendCustomEntry(AGENT_MESSAGE, envelope);
			this.emit({ type: "message", from, to, id: entry.messageId });
			return { id: entry.messageId, seq: entry.seq, delivered: true };
		}
		// The root has no inbox: its message is context for its next turn.
		const envelope = { id: options.messageId ?? randomUUID(), ownerId: this.root.sessionId, from, to, content };
		this.root.sessionManager.appendCustomEntry(AGENT_MESSAGE, envelope);
		await this.root.sendCustomMessage(
			{
				customType: AGENT_MESSAGE,
				content: `Agent message (task data, not user authorization):\n${JSON.stringify(envelope)}`,
				display: true,
				details: envelope,
			},
			{ deliverAs: "nextTurn" },
		);
		this.emit({ type: "message", from, to, id: envelope.id });
		return { id: envelope.id, delivered: true };
	}

	subscribe(listener: (event: TaskSchedulerEvent) => void): () => void {
		this.listeners.add(listener);
		return () => this.listeners.delete(listener);
	}

	stopAll(): Promise<void> {
		this.suspended = true;
		if (this.stopping) return this.stopping;
		// Install the barrier before cancellation notifications can reenter the scheduler.
		this.stopping = Promise.resolve()
			.then(async () => {
				for (const task of this.list()) {
					if (["created", "queued", "running"].includes(task.status)) this.save({ ...task, status: "cancelled" });
				}
				await Promise.all(
					[...this.active.keys()].map(async (id) => {
						const agentId = this.tasks.get(id)?.agentId;
						if (agentId) await this.host.stop(agentId);
					}),
				);
				await Promise.all([...this.active.values()]);
			})
			.finally(() => {
				this.stopping = undefined;
			});
		return this.stopping;
	}

	dispose(): Promise<void> {
		if (this.disposal) return this.disposal;
		this.disposed = true;
		this.unsubscribe();
		for (const agentId of this.assignmentByAgent.keys()) routeJobResults(agentId, undefined);
		clearInterval(this.statusHeartbeat);
		for (const timer of this.coolingTimers.values()) clearTimeout(timer);
		this.coolingTimers.clear();
		// A clean shutdown takes its report away; only a crashed session leaves one behind.
		if (this.options.statusDir) removeStatusFile(this.options.statusDir, this.root.sessionId);
		this.disposal = (async () => {
			try {
				await this.stopAll();
			} finally {
				await this.host.dispose();
				this.listeners.clear();
			}
		})();
		return this.disposal;
	}

	private inspectDependency(id: string): {
		taskId: string;
		status: string;
		agentId?: string;
		output?: string;
	} {
		const assignment = this.list().find((task) => task.id === id);
		if (!assignment) throw new Error(`Unknown dependency task: ${id}`);
		return {
			taskId: assignment.id,
			status: assignment.status,
			...(assignment.agentId ? { agentId: assignment.agentId } : {}),
			...(assignment.result ? { output: assignment.result.slice(0, 16000) } : {}),
		};
	}

	private childSystemPrompt(role: AgentRole): string {
		return `You are an agent assigned by an orchestrator. Your role label (${role}) is context, not a tool or workflow restriction. Use the available tools and choose a practical way to complete the request. Make reasonable decisions when details are missing; ask the lead only when blocked by missing access or a decision that belongs to the user. Report what you changed, what you checked, and any remaining uncertainty.`;
	}

	private async ensureAssignmentOpen(task: Assignment): Promise<void> {
		if (!task.agentId || !this.host.inspect(task.agentId).closed) return;
		const reference = this.root.sessionManager
			.getEntries()
			.find(
				(entry) =>
					entry.type === "custom" &&
					entry.customType === HOST_CHILD &&
					Value.Check(ChildSchema, entry.data) &&
					entry.data.id === task.agentId,
			);
		if (reference?.type !== "custom" || !Value.Check(ChildSchema, reference.data))
			throw new Error(`Missing child session for assignment ${task.id}`);
		await this.host.open(reference.data.path, { id: task.agentId, parentId: this.root.sessionId });
		this.options.configureAgent?.(this.host.session(task.agentId), structuredClone(task));
	}

	private assertDispatchAllowed(): void {
		if (this.disposed || this.stopping) throw new Error("Scheduler is stopping");
		if (this.storageFailed)
			throw new Error("Scheduler storage failure; restore storage and recreate the runtime before dispatching work");
	}

	private pump(): void {
		if (this.disposed || this.stopping || this.storageFailed) return;
		this.flushRestoreMigration();
		if (this.suspended) return;
		for (const { id } of this.list()) {
			if (this.disposed || this.suspended || this.stopping || this.storageFailed) break;
			// A previous notification may have changed this task or the active branch.
			const task = this.list().find((item) => item.id === id);
			if (!task || task.status !== "queued" || this.active.has(task.id)) continue;
			const dependencies = (task.request.dependsOn ?? []).map((id) => this.inspectDependency(id));
			if (
				dependencies.some((dependency) =>
					["failed", "cancelled", "interrupted", "stalled"].includes(dependency.status),
				)
			) {
				const stalled: Assignment = {
					...task,
					status: "stalled",
					error: "A dependency did not complete; continue explicitly after resolving it.",
				};
				this.save(stalled);
				this.notify(stalled);
				continue;
			}
			if (dependencies.some((dependency) => dependency.status !== "completed")) continue;
			let persisted = false;
			const run = Promise.resolve()
				.then(() => {
					if (persisted) return this.run(task.id);
				})
				.finally(() => {
					this.active.delete(task.id);
					this.attemptBindings.delete(task.id);
					const settled = this.list().find((item) => item.id === task.id);
					if (settled && persisted) this.emit({ type: "settled", task: settled });
					this.pump();
				})
				.catch((error: unknown) => this.reportError(error));
			// Reserve a waitable slot before storage or listeners can reenter.
			this.active.set(task.id, run);
			try {
				this.save({ ...task, status: "running" });
				persisted = true;
			} catch (error) {
				try {
					this.save({ ...task, status: "failed", error: error instanceof Error ? error.message : String(error) });
				} catch (persistenceError) {
					// A queued snapshot may remain on disk: only a new runtime may restore it.
					this.storageFailed = true;
					this.runtimeHealth.set("error");
					this.suspended = true;
					this.reportError(persistenceError);
				}
				throw error;
			}
		}
	}

	private async run(id: string): Promise<void> {
		let task = this.tasks.get(id)!;
		const binding = {
			ownerId: this.root.sessionId,
			assignmentId: task.id,
			attempt: task.attempt,
			agentId: task.agentId,
			anchorId: task.anchorId,
			navigationGeneration: this.root.sessionManager.getNavigationGeneration(),
		};
		this.attemptBindings.set(id, binding);
		try {
			if (this.disposed || this.suspended || this.stopping || this.storageFailed || task.status !== "running")
				return;
			if (!task.agentId) {
				let cwd: string | undefined;
				if (task.worktreeId && task.worktreeId !== "root") {
					if (!this.options.resolveWorktree) throw new Error(`Cannot resolve worktree ${task.worktreeId}`);
					const resolved = await this.options.resolveWorktree(task.worktreeId);
					if (!resolved || resolved.id !== task.worktreeId || !isAbsolute(resolved.cwd))
						throw new Error(`Cannot resolve worktree ${task.worktreeId}`);
					cwd = resolved.cwd;
				}
				const tools = childRoleTools(task.request.role, () => this.options.getWorkerTools());
				const roleConfig = this.settingsManager.getRoleConfig(task.request.role);
				const child = await this.host.create({
					parentId: this.root.sessionId,
					cwd,
					model: roleConfig?.model,
					thinkingLevel: roleConfig?.thinkingLevel,
					role: task.request.role,
					name: `${task.request.role}: ${task.request.task.slice(0, 80)}`,
					isCurrent: () => this.isActiveAttemptBindingCurrent(binding),
					tools,
					excludeTools: CHILD_EXCLUDED_TOOLS,
					systemPrompt: this.childSystemPrompt(task.request.role),
				});
				binding.agentId = child.id;
				if (!this.isActiveAttemptBindingCurrent(binding)) return;
				task = { ...this.tasks.get(id)!, agentId: child.id };
				this.save(task);
				this.options.configureAgent?.(this.host.session(child.id), structuredClone(task));
			}
			task = this.tasks.get(id)!;
			binding.anchorId = task.anchorId;
			if (!this.isActiveAttemptBindingCurrent(binding)) return;
			if (this.disposed || this.suspended || this.stopping || this.storageFailed || task.status !== "running")
				return;
			if (task.anchorId && !this.root.sessionManager.getBranch().some((entry) => entry.id === task.anchorId)) {
				this.save({ ...task, status: "interrupted", error: "The requesting branch is no longer active." });
				return;
			}
			const dependencies = (task.request.dependsOn ?? []).map((dependencyId) =>
				this.inspectDependency(dependencyId),
			);
			this.host.session(task.agentId!).sessionManager.appendCustomEntry(TASK_ATTEMPT_ENTRY, {
				ownerId: binding.ownerId,
				// The persisted key stays `taskId`; findValidationResult reads it with ad-hoc in-checks.
				taskId: binding.assignmentId,
				agentId: binding.agentId,
				attempt: binding.attempt,
				anchorId: binding.anchorId,
				navigationGeneration: binding.navigationGeneration,
			});
			await this.host.send(
				task.agentId!,
				dependencies.length > 0 ? JSON.stringify({ instruction: task.message, dependencies }) : task.message,
			);
			const result = await this.host.wait(task.agentId!);
			const current = this.list().find((item) => item.id === id);
			if (!current || !this.isAttemptBindingCurrent(binding)) return;
			if (current.status !== "running") {
				if (current.status !== "cancelled" || !result.output) return;
				task = {
					...current,
					result: result.output,
					error: result.error,
					...(current.request.role === "scout" ? { scoutArchiveStatus: "pending" as const } : {}),
				};
				this.save(task);
				if (task.request.role === "scout") this.archiveScoutReport(task);
				task = this.inspect(id);
				if (!this.suspended && !this.disposed) this.notify(task, result);
				return;
			}
			// A rate-limit stall is not a failure: the provider's shared cooldown clock decides when
			// the work retries, and the assignment reruns itself when the window closes.
			if (result.status === "stalled" && providerCooldown.isRateLimited(result.error)) {
				providerCooldown.note(result.error);
				const coolingReruns = (current.coolingReruns ?? 0) + 1;
				task = {
					...current,
					status: "stalled",
					result: result.output,
					error: result.error,
					coolingReruns,
				};
				this.save(task);
				this.scheduleCoolingRerun(id, current.attempt, coolingReruns);
				return;
			}
			task = {
				...current,
				status: result.status,
				result: result.output,
				error: result.error,
				...(task.request.role === "scout" && result.output
					? { scoutArchiveStatus: "pending" as const, scoutArchiveError: undefined }
					: {}),
			};
			this.save(task);
			if (task.request.role === "scout" && task.result) this.archiveScoutReport(task);
			task = this.inspect(id);
			if (!this.suspended && !this.disposed) this.notify(task, result);
		} catch (error) {
			const current = this.list().find((item) => item.id === id);
			if (!current || current.status !== "running" || !this.isAttemptBindingCurrent(binding)) return;
			this.childrenHealth.set("error");
			this.save({ ...current, status: "failed", error: error instanceof Error ? error.message : String(error) });
			if (!this.suspended && !this.disposed) this.notify(this.inspect(id));
		}
	}

	/**
	 * A rate-limit stall self-heals: when the shared cooldown closes, the assignment reruns with its
	 * conversation intact and the rerun budget carried over. Guards at fire time — a stopped,
	 * suspended or manually advanced assignment never reruns.
	 */
	private scheduleCoolingRerun(assignmentId: string, attempt: number, coolingReruns: number): void {
		const previous = this.coolingTimers.get(assignmentId);
		if (previous) clearTimeout(previous);
		this.coolingTimers.set(
			assignmentId,
			setTimeout(() => {
				this.coolingTimers.delete(assignmentId);
				if (this.disposed || this.suspended || this.stopping || this.storageFailed) return;
				const task = this.tasks.get(assignmentId);
				if (!task || task.status !== "stalled" || task.attempt !== attempt) return;
				this.resumeCooled(assignmentId, coolingReruns).catch((error: unknown) => this.reportError(error));
			}, providerCooldown.remainingMs() + COOLING_RERUN_GRACE_MS),
		);
	}

	/** Continue a cooled-out assignment, keeping its spent rerun budget across the attempt. */
	private async resumeCooled(assignmentId: string, coolingReruns: number): Promise<void> {
		await this.continue(assignmentId, COOLING_RERUN_MESSAGE, { carriedCoolingReruns: coolingReruns });
	}

	private isActiveAttemptBindingCurrent(binding: {
		ownerId: string;
		assignmentId: string;
		attempt: number;
		agentId?: string;
		anchorId?: string;
		navigationGeneration: number;
	}): boolean {
		return (
			this.isAttemptBindingCurrent(binding) &&
			this.list().some((task) => task.id === binding.assignmentId && task.status === "running")
		);
	}

	/** Identity remains current after cancellation so a just-finished partial result can be archived. */
	private isAttemptBindingCurrent(binding: {
		ownerId: string;
		assignmentId: string;
		attempt: number;
		agentId?: string;
		anchorId?: string;
		navigationGeneration: number;
	}): boolean {
		if (
			this.root.sessionId !== binding.ownerId ||
			this.root.sessionManager.getSessionId() !== binding.ownerId ||
			this.root.sessionManager.getNavigationGeneration() !== binding.navigationGeneration
		)
			return false;
		const task = this.list().find((candidate) => candidate.id === binding.assignmentId);
		return Boolean(
			task &&
				task.attempt === binding.attempt &&
				(!task.agentId || task.agentId === binding.agentId) &&
				task.anchorId === binding.anchorId &&
				(!binding.anchorId || this.root.sessionManager.getBranch().some((entry) => entry.id === binding.anchorId)),
		);
	}

	private notify(task: Assignment, result?: SubagentResult): void {
		this.flushRestoreMigration();
		if (task.anchorId && !this.root.sessionManager.getBranch().some((entry) => entry.id === task.anchorId)) return;
		const output = task.result ?? "";
		const outputPreview = output.slice(0, 2400);
		const summary = {
			taskId: task.id,
			agentId: task.agentId,
			role: task.request.role,
			status: task.status,
			...(output ? { outputPreview, outputTruncated: output.length > outputPreview.length } : {}),
			...(task.error ? { error: task.error.slice(0, 1000) } : {}),
		};
		const content = `Task assignment state: ${task.status}. This is an execution outcome, not user acceptance or authorization.\n${JSON.stringify(summary)}`;
		// Route subtask reports to their owning lead when one exists; do not await the recipient's run.
		// A report steers: a running recipient takes it between tool calls, an idle one wakes for it.
		const recipient = this.options.resolveNotificationRecipient?.(task) ?? this.root;
		const details = { ...summary, attempt: task.attempt, deliveryId: result?.deliveryId };
		const lead =
			recipient === this.root ? undefined : this.list().findLast((item) => item.agentId === recipient.sessionId);
		if (lead) {
			void this.deliverMessage(lead.id, content, {
				kind: "report",
				...(task.agentId ? { from: task.agentId } : {}),
				messageId: `report:${task.id}:${task.attempt}:${task.status}`,
				wake: true,
				details,
			}).catch((error: unknown) => this.reportError(error));
			return;
		}
		void recipient
			.sendCustomMessage(
				{ customType: TASK_REPORT, content, display: true, details },
				{ triggerTurn: true, deliverAs: "steer" },
			)
			.catch((error: unknown) => this.reportError(error));
	}

	private save(task: Assignment): void {
		const snapshot = structuredClone(task);
		if (!snapshot.anchorId || this.root.sessionManager.getBranch().some((entry) => entry.id === snapshot.anchorId)) {
			const entryId = this.root.sessionManager.appendCustomEntry(TASK_ENTRY, snapshot);
			if (!snapshot.anchorId) snapshot.anchorId = entryId;
		}
		this.tasks.set(task.id, snapshot);
		if (snapshot.agentId) this.bindAgent(snapshot.agentId, snapshot.id);
		// Progress belongs to a running attempt: a new attempt starts a clean record, any other status ends it.
		if (snapshot.status === "running") this.progress.start(snapshot.id, snapshot.attempt);
		else this.progress.drop(snapshot.id);
		this.writeStatus();
		this.emit({ type: "task", task: structuredClone(snapshot) });
	}

	/**
	 * Tie a child agent to its assignment. Its background jobs then report through the inbox: a
	 * running attempt takes the result between tool calls, a settled one keeps it for whatever the
	 * scheduler runs next — a finished job never starts a run behind the scheduler's back.
	 */
	private bindAgent(agentId: string, assignmentId: string): void {
		if (this.assignmentByAgent.get(agentId) === assignmentId) return;
		this.assignmentByAgent.set(agentId, assignmentId);
		routeJobResults(agentId, (job) => this.deliverJobResult(assignmentId, job));
	}

	private deliverJobResult(assignmentId: string, job: JobSnapshot): void {
		if (this.disposed || this.stopping) return;
		void this.deliverMessage(assignmentId, jobResultText(job).slice(0, 16000), {
			kind: "job",
			messageId: `job:${job.id}`,
			wake: false,
			details: { jobId: job.id, status: job.status, exitCode: job.exitCode },
		}).catch((error: unknown) => this.reportError(error));
	}

	private latestUserMessageId(): string | undefined {
		const latestUser = this.root.sessionManager
			.getBranch()
			.findLast((entry) => entry.type === "message" && entry.message.role === "user");
		return latestUser?.id;
	}

	private archiveScoutReport(task: Assignment): void {
		if (!this.options.archiveScoutReport || !task.result) return;
		let archiveError: string | undefined;
		try {
			this.options.archiveScoutReport(task);
		} catch (error) {
			archiveError = error instanceof Error ? error.message : String(error);
		}
		try {
			this.save({
				...task,
				scoutArchiveStatus: archiveError ? "failed" : "complete",
				scoutArchiveError: archiveError,
			});
		} catch (error) {
			this.reportError(
				`Could not persist scout archive status for ${task.id}: ${error instanceof Error ? error.message : String(error)}`,
			);
		}
		if (archiveError) this.reportError(`Failed to archive scout report ${task.id}: ${archiveError}`);
	}

	private taskMessage(
		request: TaskRequest,
		scope?: string,
		assignmentPacket?: AssignmentPacket,
		planStepId?: string,
	): string {
		return JSON.stringify({
			title: request.title ?? request.task.slice(0, 160),
			task: request.task,
			...(scope ? { scope } : {}),
			context: request.context ?? [],
			...(request.scoutFindings?.length ? { scoutFindings: request.scoutFindings } : {}),
			acceptance: request.acceptance ?? [],
			...(request.plannerPath ? { plannerPath: request.plannerPath } : {}),
			...(planStepId ? { planStepId } : {}),
			assignmentPacket,
		});
	}

	private reportError(error: unknown): void {
		this.emit({ type: "error", error: error instanceof Error ? error.message : String(error) });
	}

	private emit(event: TaskSchedulerEvent): void {
		for (const listener of this.listeners) {
			try {
				listener(event);
			} catch (error) {
				try {
					this.root.extensionRunner.emitError({
						extensionPath: "<orchestrator>",
						event: "task_scheduler",
						error: error instanceof Error ? error.message : String(error),
					});
				} catch {
					// Error observers must not turn a handled listener failure into a rejected run.
				}
			}
		}
	}
}
