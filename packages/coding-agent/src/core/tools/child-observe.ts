import { getCurrentTools } from "@vanora/ai/utils/transcript";
import { Type } from "typebox";
import { Value } from "typebox/value";
import type { AgentRole } from "../agent-roles.ts";
import type { ToolInfo } from "../extensions/types.ts";
import { defineTool } from "../extensions/types.ts";
import type { SessionHost } from "../session-host.ts";
import { ChildSchema, HOST_CHILD, HOST_RESULT, ReportSchema, readHostState } from "../session-host-state.ts";
import { type SessionEntry, SessionManager } from "../session-manager.ts";
import { type Assignment, AssignmentSchema, TASK_ENTRY, type TaskScheduler } from "../task-scheduler.ts";
import { latestTodos as latestTodoList } from "../todo.ts";

const DEFAULT_PAGE_SIZE = 10;
const MAX_PAGE_SIZE = 20;
const MAX_TRANSCRIPT_RECORD_CHARS = 3000;
const CHILD_LIST_TASK_PREVIEW_LENGTH = 160;

export type ChildAttemptState = "active_attempt" | "inactive_attempt" | "unknown";

export interface ChildRolePolicy {
	role: AgentRole;
	allowedToolNames: string[];
	actionRules: Array<{ toolName: string; allowedActions: string[] }>;
}

export interface ChildObserveCapabilityProvider {
	getRolePolicy(role: AgentRole): ChildRolePolicy;
	getAttemptState(task: Assignment): ChildAttemptState;
	getRootTools(): ToolInfo[];
}

export interface ToolMetadata {
	name: string;
	description: string;
	exposure?: ToolInfo["exposure"];
	namespace?: ToolInfo["namespace"];
	annotations?: ToolInfo["annotations"];
	sourceInfo?: ToolInfo["sourceInfo"];
	parameters?: ToolInfo["parameters"];
}

interface ChildCapabilities {
	subject: "child" | "new_worker";
	metadataSource: "live" | "historical" | "unknown";
	metadataScope: "child_registry" | "last_request" | "root_candidates" | "none";
	tools: ToolMetadata[];
	requestedToolName: string | null;
	metadataMissingNames: string[];
	rolePolicy: ChildRolePolicy | null;
	logicalActiveNames: string[] | null;
	nestedCallableNames: string[] | null;
	lastRequestDeclaredNames: string[] | null;
	attemptState: ChildAttemptState | "not_created";
	expectedRoleTools: string[] | null;
	expectedRoleToolsAreAvailabilityGuarantee: false;
	perCallAuthorizationRequired: true;
}

function childReferences(scheduler: TaskScheduler): Map<string, string> {
	const references = new Map<string, string>();
	for (const entry of scheduler.root.sessionManager.getEntries()) {
		if (entry.type === "custom" && entry.customType === HOST_CHILD && Value.Check(ChildSchema, entry.data)) {
			references.set(entry.data.id, entry.data.path);
		}
	}
	return references;
}

function childTasks(scheduler: TaskScheduler) {
	const currentTaskIds = new Set(scheduler.list().map((task) => task.id));
	const latestTasks = new Map<string, Assignment>();
	for (const entry of scheduler.root.sessionManager.getEntries()) {
		if (
			entry.type !== "custom" ||
			entry.customType !== TASK_ENTRY ||
			!Value.Check(AssignmentSchema, entry.data) ||
			entry.data.ownerId !== scheduler.root.sessionId
		)
			continue;
		const task = structuredClone(entry.data);
		// Normalize history from the former self-report/review-pending lifecycle for read-only inspection.
		if (task.status === "reported") task.status = "completed";
		latestTasks.set(task.id, task);
	}
	for (const task of scheduler.list()) latestTasks.set(task.id, task);
	const tasksByAgent = new Map<string, { task: Assignment; currentBranchVisible: boolean }>();
	for (const task of latestTasks.values()) {
		if (task.agentId) tasksByAgent.set(task.agentId, { task, currentBranchVisible: currentTaskIds.has(task.id) });
	}
	return tasksByAgent;
}

function readonlyChildSession(
	host: SessionHost,
	scheduler: TaskScheduler,
	id: string,
	references: Map<string, string>,
): SessionManager {
	const known = host.list(scheduler.root.sessionId).find((child) => child.id === id);
	if (known && !known.closed) return host.session(id).sessionManager;
	const path = references.get(id) ?? known?.sessionFile;
	if (!path) throw new Error("Session is not a child of the current root session");
	const manager = SessionManager.open(path);
	const state = readHostState(manager.getEntries());
	if (manager.getSessionId() !== id || state?.parentId !== scheduler.root.sessionId) {
		throw new Error("Session is not a child of the current root session");
	}
	return manager;
}

function observableMessage(entry: Extract<SessionEntry, { type: "message" }>) {
	const message = entry.message;
	if (message.role !== "assistant") return { entryId: entry.id, timestamp: entry.timestamp, message };
	return {
		entryId: entry.id,
		timestamp: entry.timestamp,
		message: {
			...message,
			// Internal reasoning blocks are not part of the observable transcript.
			content: message.content.filter((part) => part.type !== "thinking"),
		},
	};
}

function transcriptEntries(entries: SessionEntry[]): Array<Record<string, unknown>> {
	const records: Array<Record<string, unknown>> = [];
	for (const entry of entries) {
		if (entry.type === "message" && ["user", "assistant", "toolResult"].includes(entry.message.role)) {
			records.push(observableMessage(entry));
		} else if (entry.type === "custom_message" && entry.display) {
			// Only the explicitly user-visible content is observable; extension details stay private.
			records.push({ entryId: entry.id, timestamp: entry.timestamp, type: entry.type, content: entry.content });
		} else if (entry.type === "compaction" || entry.type === "branch_summary") {
			records.push({ entryId: entry.id, timestamp: entry.timestamp, type: entry.type, summary: entry.summary });
		}
	}
	return records;
}

function projectToolMetadata(
	info: ToolInfo | { name: string; description: string; parameters?: ToolInfo["parameters"] },
	includeParameters: boolean,
): ToolMetadata {
	if (!("exposure" in info)) {
		return {
			name: info.name,
			description: info.description,
			...(includeParameters && info.parameters ? { parameters: info.parameters } : {}),
		};
	}
	return {
		name: info.name,
		description: info.description,
		exposure: info.exposure,
		...(info.namespace ? { namespace: info.namespace } : {}),
		...(info.annotations ? { annotations: info.annotations } : {}),
		...(info.sourceInfo ? { sourceInfo: info.sourceInfo } : {}),
		...(includeParameters ? { parameters: info.parameters } : {}),
	};
}

function childCapabilities(
	manager: SessionManager,
	runtime: ReturnType<SessionHost["session"]> | undefined,
	task: Assignment | undefined,
	provider: ChildObserveCapabilityProvider,
	toolName?: string,
): ChildCapabilities {
	const rolePolicy = task ? provider.getRolePolicy(task.request.role) : null;
	const declaredTools = getCurrentTools(manager.buildSessionContext().messages);
	const lastRequestDeclaredNames = declaredTools.length > 0 ? declaredTools.map((tool) => tool.name) : null;
	const requested = (name: string) => toolName === undefined || toolName === name;
	const expectedRoleTools = rolePolicy?.allowedToolNames ?? null;
	const base = {
		requestedToolName: toolName ?? null,
		rolePolicy,
		expectedRoleTools,
		expectedRoleToolsAreAvailabilityGuarantee: false as const,
		perCallAuthorizationRequired: true as const,
	};

	if (runtime) {
		const registry = runtime.getAllTools().filter((tool) => tool.exposure !== "hidden" && requested(tool.name));
		const allNames = new Set(
			runtime
				.getAllTools()
				.filter((tool) => tool.exposure !== "hidden")
				.map((tool) => tool.name),
		);
		const missing = [
			...(toolName && !allNames.has(toolName) ? [toolName] : []),
			...(expectedRoleTools?.filter((name) => !allNames.has(name)) ?? []),
		];
		return {
			...base,
			subject: "child",
			metadataSource: "live",
			metadataScope: "child_registry",
			tools: registry.map((tool) => projectToolMetadata(tool, toolName !== undefined)),
			metadataMissingNames: [...new Set(missing)],
			logicalActiveNames: runtime.getActiveToolNames(),
			nestedCallableNames: runtime.getCallableToolNames(),
			lastRequestDeclaredNames,
			attemptState: task ? provider.getAttemptState(task) : "unknown",
		};
	}

	if (declaredTools.length > 0) {
		const names = new Set(declaredTools.map((tool) => tool.name));
		return {
			...base,
			subject: "child",
			metadataSource: "historical",
			metadataScope: "last_request",
			tools: declaredTools
				.filter((tool) => requested(tool.name))
				.map((tool) => projectToolMetadata(tool, toolName !== undefined)),
			metadataMissingNames: toolName && !names.has(toolName) ? [toolName] : [],
			logicalActiveNames: null,
			nestedCallableNames: null,
			lastRequestDeclaredNames,
			attemptState: task ? provider.getAttemptState(task) : "unknown",
		};
	}

	return {
		...base,
		subject: "child",
		metadataSource: "unknown",
		metadataScope: "none",
		tools: [],
		metadataMissingNames: toolName ? [toolName] : [],
		logicalActiveNames: null,
		nestedCallableNames: null,
		lastRequestDeclaredNames: null,
		attemptState: task ? provider.getAttemptState(task) : "unknown",
	};
}

function prospectiveWorkerCapabilities(provider: ChildObserveCapabilityProvider, toolName?: string): ChildCapabilities {
	const rolePolicy = provider.getRolePolicy("worker");
	const candidates = new Map(
		provider
			.getRootTools()
			.filter((tool) => tool.exposure !== "hidden" && rolePolicy.allowedToolNames.includes(tool.name))
			.map((tool) => [tool.name, tool]),
	);
	const missing = rolePolicy.allowedToolNames.filter((name) => !candidates.has(name));
	if (toolName && !candidates.has(toolName)) missing.push(toolName);
	const names = toolName ? (candidates.has(toolName) ? [toolName] : []) : [...candidates.keys()];
	return {
		subject: "new_worker",
		metadataSource: names.length > 0 ? "live" : "unknown",
		metadataScope: "root_candidates",
		tools: names.map((name) => projectToolMetadata(candidates.get(name)!, toolName !== undefined)),
		requestedToolName: toolName ?? null,
		metadataMissingNames: [...new Set(missing)],
		rolePolicy,
		logicalActiveNames: null,
		nestedCallableNames: null,
		lastRequestDeclaredNames: null,
		attemptState: "not_created",
		expectedRoleTools: rolePolicy.allowedToolNames,
		expectedRoleToolsAreAvailabilityGuarantee: false,
		perCallAuthorizationRequired: true,
	};
}

function rejectUnexpectedFields(action: string, params: object, allowedFields: readonly string[]): void {
	const unexpected = Object.keys(params).filter(
		(field) =>
			field !== "action" &&
			!allowedFields.includes(field) &&
			(params as Record<string, unknown>)[field] !== undefined,
	);
	if (unexpected.length > 0) throw new Error(`${action} does not accept field(s): ${unexpected.join(", ")}`);
}

const listParameters = Type.Object(
	{
		action: Type.Literal("list"),
		offset: Type.Optional(Type.Integer({ minimum: 0 })),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: MAX_PAGE_SIZE })),
	},
	{ additionalProperties: false },
);
const inspectSessionTranscriptParameters = Type.Object(
	{
		action: Type.Literal("inspect"),
		sessionId: Type.String({ minLength: 1 }),
		offset: Type.Optional(Type.Integer({ minimum: 0 })),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: MAX_PAGE_SIZE })),
		resultOffset: Type.Optional(Type.Integer({ minimum: 0 })),
		resultLimit: Type.Optional(Type.Integer({ minimum: 1, maximum: 8000 })),
	},
	{ additionalProperties: false },
);
const inspectSessionFragmentParameters = Type.Object(
	{
		action: Type.Literal("inspect"),
		sessionId: Type.String({ minLength: 1 }),
		offset: Type.Optional(Type.Integer({ minimum: 0 })),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: MAX_PAGE_SIZE })),
		resultOffset: Type.Optional(Type.Integer({ minimum: 0 })),
		resultLimit: Type.Optional(Type.Integer({ minimum: 1, maximum: 8000 })),
		fragmentEntryId: Type.String({ minLength: 1 }),
		fragmentOffset: Type.Integer({ minimum: 0 }),
		fragmentLimit: Type.Integer({ minimum: 1, maximum: 8000 }),
	},
	{ additionalProperties: false },
);
const inspectTaskTranscriptParameters = Type.Object(
	{
		action: Type.Literal("inspect"),
		assignmentId: Type.String({ minLength: 1, description: "Assignment id identifying one assignment" }),
		offset: Type.Optional(Type.Integer({ minimum: 0 })),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: MAX_PAGE_SIZE })),
		resultOffset: Type.Optional(Type.Integer({ minimum: 0 })),
		resultLimit: Type.Optional(Type.Integer({ minimum: 1, maximum: 8000 })),
	},
	{ additionalProperties: false },
);
const inspectTaskFragmentParameters = Type.Object(
	{
		action: Type.Literal("inspect"),
		assignmentId: Type.String({ minLength: 1, description: "Assignment id identifying one assignment" }),
		offset: Type.Optional(Type.Integer({ minimum: 0 })),
		limit: Type.Optional(Type.Integer({ minimum: 1, maximum: MAX_PAGE_SIZE })),
		resultOffset: Type.Optional(Type.Integer({ minimum: 0 })),
		resultLimit: Type.Optional(Type.Integer({ minimum: 1, maximum: 8000 })),
		fragmentEntryId: Type.String({ minLength: 1 }),
		fragmentOffset: Type.Integer({ minimum: 0 }),
		fragmentLimit: Type.Integer({ minimum: 1, maximum: 8000 }),
	},
	{ additionalProperties: false },
);
const inspectSessionToolParameters = Type.Object(
	{
		action: Type.Literal("inspect"),
		sessionId: Type.String({ minLength: 1 }),
		toolName: Type.String({ minLength: 1 }),
	},
	{ additionalProperties: false },
);
const inspectTaskToolParameters = Type.Object(
	{
		action: Type.Literal("inspect"),
		assignmentId: Type.String({ minLength: 1, description: "Assignment id identifying one assignment" }),
		toolName: Type.String({ minLength: 1 }),
	},
	{ additionalProperties: false },
);
const inspectProspectiveWorkerParameters = Type.Object(
	{
		action: Type.Literal("inspect"),
		prospectiveWorker: Type.Literal(true),
		toolName: Type.Optional(Type.String({ minLength: 1 })),
	},
	{ additionalProperties: false },
);
const parameters = Type.Union([
	listParameters,
	inspectSessionTranscriptParameters,
	inspectSessionFragmentParameters,
	inspectTaskTranscriptParameters,
	inspectTaskFragmentParameters,
	inspectSessionToolParameters,
	inspectTaskToolParameters,
	inspectProspectiveWorkerParameters,
]);

interface ChildObserveInspectParameters {
	action: "inspect";
	sessionId?: string;
	assignmentId?: string;
	prospectiveWorker?: true;
	toolName?: string;
	offset?: number;
	limit?: number;
	resultOffset?: number;
	resultLimit?: number;
	fragmentEntryId?: string;
	fragmentOffset?: number;
	fragmentLimit?: number;
}

/** Root-only read access to associated child sessions and their persisted observable transcript. */
export function createChildObserveTool(
	host: SessionHost,
	scheduler: TaskScheduler,
	capabilityProvider: ChildObserveCapabilityProvider,
) {
	return defineTool<typeof parameters, unknown>({
		name: "child_observe",
		label: "Child observe",
		description:
			"`list` returns short child IDs, roles, statuses, and task previews, each keyed by assignmentId. Use `inspect` with exactly one of sessionId, assignmentId, or prospectiveWorker=true to read a child transcript or optional capability metadata; assignmentId identifies one assignment (one agent execution). Capability inspection is informational only and is not a dispatch prerequisite. Add toolName to inspect one tool's metadata; transcript pagination fields cannot be combined with toolName. Transcript pages are bounded; large records and task reports return fragment instructions. For a fragment, provide fragmentEntryId, fragmentOffset, and fragmentLimit together. Child inspection uses live runtime metadata when loaded; otherwise it reads only recorded tool declarations from a read-only session without reopening runtimes or running extensions/models. Historical and root-candidate metadata are not availability guarantees. Records include user/assistant/tool calls and results and visible custom messages, not hidden state or model-internal thinking.",
		exposure: "model-only",
		parameters,
		async execute(_toolCallId, params, signal) {
			signal?.throwIfAborted();
			const references = childReferences(scheduler);
			const tasksByAgent = childTasks(scheduler);
			if (params.action === "list") {
				rejectUnexpectedFields(params.action, params, ["offset", "limit"]);
				const hosted = new Map(host.list(scheduler.root.sessionId).map((child) => [child.id, child]));
				const ids = new Set([...references.keys(), ...hosted.keys(), ...tasksByAgent.keys()]);
				const summaries = [...ids].map((id) => {
					const snapshot = tasksByAgent.get(id);
					const task = snapshot?.task;
					const info = hosted.get(id);
					return {
						assignmentId: task?.id ?? null,
						agentId: id,
						role: task?.request.role ?? null,
						task: task?.request.task.slice(0, CHILD_LIST_TASK_PREVIEW_LENGTH) ?? null,
						taskTruncated: Boolean(task && task.request.task.length > CHILD_LIST_TASK_PREVIEW_LENGTH),
						status: task?.status ?? null,
						attempt: task?.attempt ?? null,
						onCurrentBranch: snapshot?.currentBranchVisible ?? false,
						runtimeState: info ? (info.closed ? "closed" : "loaded") : "not_loaded",
					};
				});
				const offset = params.offset ?? 0;
				const limit = params.limit ?? DEFAULT_PAGE_SIZE;
				if (limit > MAX_PAGE_SIZE) throw new Error(`limit must not exceed ${MAX_PAGE_SIZE}`);
				const children = summaries.slice(offset, offset + limit);
				const details = {
					children,
					pagination: {
						offset,
						limit,
						total: summaries.length,
						nextOffset: offset + children.length < summaries.length ? offset + children.length : null,
					},
				};
				return { content: [{ type: "text", text: JSON.stringify(details) }], details };
			}

			const inspectParams = params as ChildObserveInspectParameters;
			const selectors =
				Number(Boolean(inspectParams.sessionId)) +
				Number(Boolean(inspectParams.assignmentId)) +
				Number(Boolean(inspectParams.prospectiveWorker));
			if (selectors !== 1)
				throw new Error("inspect requires exactly one of sessionId, assignmentId, or prospectiveWorker=true");
			if (inspectParams.prospectiveWorker) {
				rejectUnexpectedFields(params.action, params, ["prospectiveWorker", "toolName"]);
				const capabilities = prospectiveWorkerCapabilities(capabilityProvider, inspectParams.toolName);
				return { content: [{ type: "text", text: JSON.stringify({ capabilities }) }], details: { capabilities } };
			}
			const selectorField = inspectParams.sessionId ? "sessionId" : "assignmentId";
			if (inspectParams.toolName) {
				rejectUnexpectedFields(params.action, params, [selectorField, "toolName"]);
			} else {
				rejectUnexpectedFields(params.action, params, [
					selectorField,
					"offset",
					"limit",
					"resultOffset",
					"resultLimit",
					"fragmentEntryId",
					"fragmentOffset",
					"fragmentLimit",
				]);
			}
			if (
				inspectParams.toolName &&
				(inspectParams.offset !== undefined ||
					inspectParams.limit !== undefined ||
					inspectParams.resultOffset !== undefined ||
					inspectParams.resultLimit !== undefined ||
					inspectParams.fragmentEntryId ||
					inspectParams.fragmentOffset !== undefined ||
					inspectParams.fragmentLimit !== undefined)
			)
				throw new Error("toolName inspection does not accept transcript parameters");
			const hasFragmentParameter =
				inspectParams.fragmentEntryId !== undefined ||
				inspectParams.fragmentOffset !== undefined ||
				inspectParams.fragmentLimit !== undefined;
			if (
				hasFragmentParameter &&
				(!inspectParams.fragmentEntryId ||
					inspectParams.fragmentOffset === undefined ||
					inspectParams.fragmentLimit === undefined)
			)
				throw new Error("entry fragments require fragmentEntryId, fragmentOffset, and fragmentLimit together");
			let task = inspectParams.assignmentId
				? (scheduler.list().find((candidate) => candidate.id === inspectParams.assignmentId) ??
					[...tasksByAgent.values()].find((snapshot) => snapshot.task.id === inspectParams.assignmentId)?.task)
				: undefined;
			if (inspectParams.assignmentId && !task)
				throw new Error("Assignment does not belong to the current root session");
			const id = task?.agentId ?? inspectParams.sessionId;
			if (!id) throw new Error("Assignment has no associated child session");
			const hosted = host.list(scheduler.root.sessionId).find((child) => child.id === id);
			const runtime = hosted && !hosted.closed ? host.session(id) : undefined;
			const sessionManager = readonlyChildSession(host, scheduler, id, references);
			const taskSnapshot = tasksByAgent.get(id);
			task ??= taskSnapshot?.task;
			const state = readHostState(sessionManager.getEntries());
			const capabilities = childCapabilities(
				sessionManager,
				runtime,
				task,
				capabilityProvider,
				inspectParams.toolName,
			);
			if (inspectParams.toolName) {
				const details = {
					task: task
						? {
								assignmentId: task.id,
								agentId: id,
								role: task.request.role,
								status: task.status,
								attempt: task.attempt,
							}
						: null,
					session: {
						id,
						parentId: state?.parentId,
						stage: state?.stage ?? hosted?.stage ?? "working",
						execution: state?.execution ?? hosted?.execution ?? "idle",
						closed: hosted?.closed ?? true,
					},
					capabilities,
				};
				return { content: [{ type: "text", text: JSON.stringify(details) }], details };
			}
			const reportEntry = sessionManager
				.getEntries()
				.findLast((entry) => entry.type === "custom" && entry.customType === HOST_RESULT);
			const savedResult =
				reportEntry?.type === "custom" && Value.Check(ReportSchema, reportEntry.data)
					? reportEntry.data.result
					: undefined;
			const records = transcriptEntries(sessionManager.getBranch());
			const offset = inspectParams.offset ?? 0;
			const limit = inspectParams.limit ?? DEFAULT_PAGE_SIZE;
			if (limit > MAX_PAGE_SIZE) throw new Error(`limit must not exceed ${MAX_PAGE_SIZE}`);
			const page = records.slice(offset, offset + limit).map((record) => {
				const serialized = JSON.stringify(record);
				if (serialized.length <= MAX_TRANSCRIPT_RECORD_CHARS) return record;
				return {
					entryId: record.entryId,
					timestamp: record.timestamp,
					type: "large_record",
					serializedChars: serialized.length,
					readWith: { fragmentEntryId: record.entryId, fragmentOffset: 0, fragmentLimit: 8000 },
				};
			});
			const executionResult = savedResult ?? hosted?.result;
			const reportCharacters = Array.from(task?.result ?? executionResult?.output ?? "");
			const resultOffset = inspectParams.resultOffset ?? 0;
			const resultLimit = inspectParams.resultLimit ?? 4000;
			const resultChunk = reportCharacters.slice(resultOffset, resultOffset + resultLimit).join("");
			const resultNextOffset =
				resultOffset + Math.min(resultLimit, reportCharacters.length - resultOffset) < reportCharacters.length
					? resultOffset + Math.min(resultLimit, reportCharacters.length - resultOffset)
					: null;
			const fragmentRecord = inspectParams.fragmentEntryId
				? records.find((record) => record.entryId === inspectParams.fragmentEntryId)
				: undefined;
			if (inspectParams.fragmentEntryId && !fragmentRecord) throw new Error("Transcript entry was not found");
			const fragmentText = fragmentRecord ? JSON.stringify(fragmentRecord) : undefined;
			const fragmentCharacters = fragmentText ? Array.from(fragmentText) : [];
			const fragmentOffset = inspectParams.fragmentOffset ?? 0;
			const fragmentLimit = inspectParams.fragmentLimit ?? 4000;
			const errors = new Set<string>();
			if (hosted?.result?.error) errors.add(hosted.result.error);
			if (savedResult?.error) errors.add(savedResult.error);
			for (const entry of sessionManager.getBranch()) {
				if (
					entry.type === "message" &&
					entry.message.role === "assistant" &&
					entry.message.stopReason === "error" &&
					entry.message.errorMessage
				) {
					errors.add(entry.message.errorMessage);
				}
			}
			const result = {
				task: task
					? {
							assignmentId: task.id,
							agentId: id,
							role: task.request.role,
							status: task.status,
							attempt: task.attempt,
							currentBranchVisible: taskSnapshot?.currentBranchVisible ?? true,
							request: task.request,
							result: {
								offset: resultOffset,
								limit: resultLimit,
								total: reportCharacters.length,
								text: resultChunk,
								nextOffset:
									resultOffset + Math.min(resultLimit, reportCharacters.length - resultOffset) <
									reportCharacters.length
										? resultOffset + Math.min(resultLimit, reportCharacters.length - resultOffset)
										: null,
							},
							error: task.error,
							scoutArchiveStatus: task.scoutArchiveStatus,
							scoutArchiveError: task.scoutArchiveError,
						}
					: null,
				capabilities,
				session: {
					id,
					parentId: state?.parentId,
					cwd: sessionManager.getCwd(),
					sessionFile: sessionManager.getSessionFile(),
					stage: state?.stage ?? hosted?.stage ?? "working",
					execution: state?.execution ?? hosted?.execution ?? "idle",
					closed: hosted?.closed ?? true,
					result: executionResult
						? {
								...executionResult,
								output: task
									? { total: reportCharacters.length, nextOffset: resultNextOffset, readFrom: "task.result" }
									: {
											offset: resultOffset,
											limit: resultLimit,
											total: reportCharacters.length,
											text: resultChunk,
											nextOffset: resultNextOffset,
										},
							}
						: null,
					executionError: [...errors],
				},
				todo: latestTodoList(sessionManager.getBranch()),
				transcript: inspectParams.fragmentEntryId
					? {
							entryId: inspectParams.fragmentEntryId,
							offset: fragmentOffset,
							limit: fragmentLimit,
							total: fragmentCharacters.length,
							text: fragmentCharacters.slice(fragmentOffset, fragmentOffset + fragmentLimit).join(""),
							nextOffset:
								fragmentOffset + fragmentLimit < fragmentCharacters.length
									? fragmentOffset + fragmentLimit
									: null,
						}
					: {
							offset,
							limit,
							total: records.length,
							nextOffset: offset + page.length < records.length ? offset + page.length : null,
							entries: page,
						},
			};
			return { content: [{ type: "text", text: JSON.stringify(result) }], details: result };
		},
	});
}
