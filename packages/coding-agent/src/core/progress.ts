/** Facts about what a running assignment's child session last did, fed by the session's own events. */
import type { AgentSessionEvent } from "./agent-session.ts";

/** What the child session did: an attempt start, a tool call boundary, a finished reply, or a model retry. */
export type ProgressActionKind = "start" | "tool_start" | "tool_end" | "message" | "retry_start" | "retry_end";

export interface ProgressAction {
	kind: ProgressActionKind;
	toolName?: string;
	at: number;
}

/** Whether the model request is being retried after a provider error. */
export interface RetryState {
	inRetry: boolean;
	/** The retry attempt in progress or last made; 0 before any retry. */
	attempt: number;
	lastError?: string;
	/** When the current retry run started; undefined outside a retry. */
	since?: number;
}

export interface ProgressFacts {
	assignmentId: string;
	/** The assignment attempt these facts belong to. */
	attempt: number;
	/** Whether the child session is still hosted and open. */
	alive: boolean;
	lastAction: ProgressAction;
	/** When this attempt started. */
	startedAt: number;
	/** When the attempt last moved: its start, a tool call boundary, or a finished reply. Retries do not count. */
	lastProgressAt: number;
	/** Milliseconds since `lastProgressAt`. */
	silentMs: number;
	retry: RetryState;
	/** The oldest tool call still running, if any: an open call is the attempt working, however long. */
	openTool?: { toolName: string; since: number };
}

interface Entry {
	attempt: number;
	alive: boolean;
	startedAt: number;
	lastAction: ProgressAction;
	lastProgressAt: number;
	retry: RetryState;
	/** Tool calls started and not yet ended, by call id, in start order. */
	openTools: Map<string, { toolName: string; since: number }>;
}

/** Records the running attempt of each assignment; the supervisor decides what a silence means. */
export class ProgressTracker {
	private readonly entries = new Map<string, Entry>();

	/** A new attempt starts with a clean record; repeating it for the same attempt keeps what was recorded. */
	start(assignmentId: string, attempt: number, at = Date.now()): void {
		if (this.entries.get(assignmentId)?.attempt === attempt) return;
		this.entries.set(assignmentId, {
			attempt,
			alive: true,
			lastAction: { kind: "start", at },
			startedAt: at,
			lastProgressAt: at,
			retry: { inRetry: false, attempt: 0 },
			openTools: new Map(),
		});
	}

	/** Fold one child session event into the attempt's record; other events and unknown assignments are ignored. */
	observe(assignmentId: string, event: AgentSessionEvent, at = Date.now()): void {
		const entry = this.entries.get(assignmentId);
		if (!entry) return;
		switch (event.type) {
			case "tool_execution_start":
			case "tool_execution_end":
				entry.lastAction = {
					kind: event.type === "tool_execution_start" ? "tool_start" : "tool_end",
					toolName: event.toolName,
					at,
				};
				entry.lastProgressAt = at;
				if (event.type === "tool_execution_start")
					entry.openTools.set(event.toolCallId, { toolName: event.toolName, since: at });
				else entry.openTools.delete(event.toolCallId);
				return;
			case "message_end":
				if (!("role" in event.message) || event.message.role !== "assistant") return;
				entry.lastAction = { kind: "message", at };
				// A failed reply is what the retry that follows it is about, not progress.
				if (event.message.stopReason !== "error") entry.lastProgressAt = at;
				return;
			case "auto_retry_start":
				entry.lastAction = { kind: "retry_start", at };
				entry.retry = {
					inRetry: true,
					attempt: event.attempt,
					lastError: event.errorMessage,
					since: entry.retry.inRetry ? entry.retry.since : at,
				};
				return;
			case "auto_retry_end":
				entry.lastAction = { kind: "retry_end", at };
				entry.retry = {
					inRetry: false,
					attempt: event.attempt,
					...(event.finalError !== undefined
						? { lastError: event.finalError }
						: entry.retry.lastError !== undefined
							? { lastError: entry.retry.lastError }
							: {}),
				};
				return;
		}
	}

	setAlive(assignmentId: string, alive: boolean): void {
		const entry = this.entries.get(assignmentId);
		if (entry) entry.alive = alive;
	}

	facts(assignmentId: string, now = Date.now()): ProgressFacts | undefined {
		const entry = this.entries.get(assignmentId);
		if (!entry) return undefined;
		const openTool = entry.openTools.values().next().value;
		return {
			assignmentId,
			attempt: entry.attempt,
			alive: entry.alive,
			lastAction: { ...entry.lastAction },
			startedAt: entry.startedAt,
			lastProgressAt: entry.lastProgressAt,
			silentMs: Math.max(0, now - entry.lastProgressAt),
			retry: { ...entry.retry },
			...(openTool ? { openTool: { ...openTool } } : {}),
		};
	}

	all(now = Date.now()): ProgressFacts[] {
		return [...this.entries.keys()].flatMap((id) => {
			const facts = this.facts(id, now);
			return facts ? [facts] : [];
		});
	}

	/** Forget an attempt that ended; the next attempt starts a new record. */
	drop(assignmentId: string): void {
		this.entries.delete(assignmentId);
	}
}
