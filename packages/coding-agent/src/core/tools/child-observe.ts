import { StringEnum } from "@vanora/ai";
import { Type } from "typebox";
import { Value } from "typebox/value";
import { defineTool } from "../extensions/types.ts";
import type { SessionHost } from "../session-host.ts";
import { ChildSchema, HOST_CHILD, HOST_RESULT, ReportSchema, readHostState } from "../session-host-state.ts";
import { type SessionEntry, SessionManager } from "../session-manager.ts";
import { type ScheduledTask, TASK_ENTRY, type TaskScheduler, TaskSchema } from "../task-scheduler.ts";
import { latestTodos as latestTodoList } from "../todo.ts";

const DEFAULT_PAGE_SIZE = 10;
const MAX_PAGE_SIZE = 20;
const MAX_TRANSCRIPT_RECORD_CHARS = 3000;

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
	const latestTasks = new Map<string, ScheduledTask>();
	for (const entry of scheduler.root.sessionManager.getEntries()) {
		if (
			entry.type !== "custom" ||
			entry.customType !== TASK_ENTRY ||
			!Value.Check(TaskSchema, entry.data) ||
			entry.data.ownerId !== scheduler.root.sessionId
		)
			continue;
		latestTasks.set(entry.data.id, structuredClone(entry.data));
	}
	for (const task of scheduler.list()) latestTasks.set(task.id, task);
	for (const task of latestTasks.values()) {
		if (task.status === "completed" && !task.completionEvidence?.length) task.status = "reported";
	}
	const tasksByAgent = new Map<string, { task: ScheduledTask; currentBranchVisible: boolean }>();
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

/** Root-only read access to associated child sessions and their persisted observable transcript. */
export function createChildObserveTool(host: SessionHost, scheduler: TaskScheduler) {
	const parameters = Type.Object(
		{
			action: StringEnum(["list", "inspect"] as const),
			sessionId: Type.Optional(Type.String()),
			taskId: Type.Optional(Type.String()),
			offset: Type.Optional(Type.Integer({ minimum: 0 })),
			limit: Type.Optional(Type.Integer({ minimum: 1, maximum: MAX_PAGE_SIZE })),
			resultOffset: Type.Optional(Type.Integer({ minimum: 0 })),
			resultLimit: Type.Optional(Type.Integer({ minimum: 1, maximum: 8000 })),
			fragmentEntryId: Type.Optional(Type.String()),
			fragmentOffset: Type.Optional(Type.Integer({ minimum: 0 })),
			fragmentLimit: Type.Optional(Type.Integer({ minimum: 1, maximum: 8000 })),
		},
		{ additionalProperties: false },
	);
	return defineTool<typeof parameters, unknown>({
		name: "child_observe",
		label: "Child observe",
		description:
			"Inspect this root's child references and observable records. Listing reads lightweight snapshots without reopening child runtimes. Inspect uses persisted read-only sessions, does not run extensions or models, and never infers task equivalence. Transcript pages are bounded; large records and task reports return fragment instructions, then use fragmentEntryId/resultOffset to continue until nextOffset is null. Records include user/assistant/tool calls and results and visible custom messages, not hidden state or model-internal thinking.",
		exposure: "model-only",
		parameters,
		async execute(_toolCallId, params, signal) {
			signal?.throwIfAborted();
			const references = childReferences(scheduler);
			const tasksByAgent = childTasks(scheduler);
			if (params.action === "list") {
				if (
					params.sessionId ||
					params.taskId ||
					params.offset !== undefined ||
					params.limit !== undefined ||
					params.resultOffset !== undefined ||
					params.resultLimit !== undefined ||
					params.fragmentEntryId ||
					params.fragmentOffset !== undefined ||
					params.fragmentLimit !== undefined
				) {
					throw new Error("list does not accept inspect parameters");
				}
				const hosted = new Map(host.list(scheduler.root.sessionId).map((child) => [child.id, child]));
				const ids = new Set([...references.keys(), ...hosted.keys(), ...tasksByAgent.keys()]);
				const children = [...ids].map((id) => {
					const snapshot = tasksByAgent.get(id);
					const task = snapshot?.task;
					const info = hosted.get(id);
					return {
						taskId: task?.id ?? null,
						agentId: id,
						role: task?.request.role ?? null,
						status: task?.status ?? info?.result?.status ?? info?.execution ?? "unavailable",
						attempt: task?.attempt ?? null,
						currentBranchVisible: snapshot?.currentBranchVisible ?? false,
						metadataAvailable: Boolean(task),
					};
				});
				return { content: [{ type: "text", text: JSON.stringify(children) }], details: children };
			}

			if (Boolean(params.sessionId) === Boolean(params.taskId)) {
				throw new Error("inspect requires exactly one of sessionId or taskId");
			}
			if (params.resultOffset !== undefined && !params.taskId && !params.sessionId)
				throw new Error("result fragments require taskId or sessionId");
			if (params.fragmentEntryId && (params.fragmentOffset === undefined || params.fragmentLimit === undefined))
				throw new Error("entry fragments require fragmentOffset and fragmentLimit");
			let task = params.taskId
				? (scheduler.list().find((candidate) => candidate.id === params.taskId) ??
					[...tasksByAgent.values()].find((snapshot) => snapshot.task.id === params.taskId)?.task)
				: undefined;
			if (params.taskId && !task) throw new Error("Task does not belong to the current root session");
			const id = task?.agentId ?? params.sessionId;
			if (!id) throw new Error("Task has no associated child session");
			const sessionManager = readonlyChildSession(host, scheduler, id, references);
			const taskSnapshot = tasksByAgent.get(id);
			task ??= taskSnapshot?.task;
			const hosted = host.list(scheduler.root.sessionId).find((child) => child.id === id);
			const state = readHostState(sessionManager.getEntries());
			const reportEntry = sessionManager
				.getEntries()
				.findLast((entry) => entry.type === "custom" && entry.customType === HOST_RESULT);
			const savedResult =
				reportEntry?.type === "custom" && Value.Check(ReportSchema, reportEntry.data)
					? reportEntry.data.result
					: undefined;
			const records = transcriptEntries(sessionManager.getBranch());
			const offset = params.offset ?? 0;
			const limit = params.limit ?? DEFAULT_PAGE_SIZE;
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
			const resultOffset = params.resultOffset ?? 0;
			const resultLimit = params.resultLimit ?? 4000;
			const resultChunk = reportCharacters.slice(resultOffset, resultOffset + resultLimit).join("");
			const resultNextOffset =
				resultOffset + Math.min(resultLimit, reportCharacters.length - resultOffset) < reportCharacters.length
					? resultOffset + Math.min(resultLimit, reportCharacters.length - resultOffset)
					: null;
			const fragmentRecord = params.fragmentEntryId
				? records.find((record) => record.entryId === params.fragmentEntryId)
				: undefined;
			if (params.fragmentEntryId && !fragmentRecord) throw new Error("Transcript entry was not found");
			const fragmentText = fragmentRecord ? JSON.stringify(fragmentRecord) : undefined;
			const fragmentCharacters = fragmentText ? Array.from(fragmentText) : [];
			const fragmentOffset = params.fragmentOffset ?? 0;
			const fragmentLimit = params.fragmentLimit ?? 4000;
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
							taskId: task.id,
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
				transcript: params.fragmentEntryId
					? {
							entryId: params.fragmentEntryId,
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
