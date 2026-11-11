/**
 * Human attention: which open pending items actually need the user right now. An item alone never
 * notifies; it only does while it blocks something no other work is moving past, and the notice is
 * retracted the moment that stops being true. Execution stays silent.
 */

import type { PendingKind } from "./task-tree.ts";

/**
 * Kinds that may ever reach the user: expectation, open questions (a plan proposal is one),
 * blocked reports, delivery and landing gates. Anything else (no kind, or a kind this build does
 * not know) only lands in the ledger.
 */
export const ATTENTION_KINDS: Readonly<Record<PendingKind, true>> = {
	expectation: true,
	question: true,
	plan: true,
	blocked: true,
	delivery: true,
	landing_request: true,
	landing_land: true,
};

/** The fields of an open pending item the attention rule reads. */
export interface AttentionItem {
	id: string;
	taskId?: string;
	/** Restored sessions can carry kinds this build no longer knows; those never notify. */
	kind?: string;
	blocking: "global" | "task" | "none";
	/** What the answer gates, in human words; empty means it gates nothing. */
	blocksWhat?: readonly string[];
	createdAt: number;
	answer?: string;
}

export interface AttentionTaskState {
	taskId: string;
	/** The task's lead or one of its subtasks is running or queued. */
	working: boolean;
}

/** One merged notice per task (or one for cross-task items) at this moment. */
export interface AttentionNotice {
	/** Stable identity: the task id, or {@link CROSS_TASK_NOTICE} for items with no task. */
	key: string;
	taskId?: string;
	itemIds: string[];
	/** Union of the blocked actions, in first-seen order. */
	blocksWhat: string[];
	/** Creation time of the oldest item in the notice. */
	since: number;
}

export const CROSS_TASK_NOTICE = "__cross__";

function blocks(item: AttentionItem, working: ReadonlySet<string>): boolean {
	if (item.answer !== undefined) return false;
	if (item.kind === undefined || !Object.hasOwn(ATTENTION_KINDS, item.kind)) return false;
	if (!item.blocksWhat?.some((entry) => entry.trim())) return false;
	// A global item stops more than its own task, so other work moving on does not unblock it.
	if (item.taskId === undefined || item.blocking === "global") return true;
	return !working.has(item.taskId);
}

/** Active notices for the open items; ordered by the oldest waiting item first. */
export function attentionNotices(
	items: readonly AttentionItem[],
	taskStates: readonly AttentionTaskState[],
): AttentionNotice[] {
	const working = new Set(taskStates.filter((state) => state.working).map((state) => state.taskId));
	const notices = new Map<string, AttentionNotice>();
	for (const item of items) {
		if (!blocks(item, working)) continue;
		const key = item.taskId ?? CROSS_TASK_NOTICE;
		const notice = notices.get(key) ?? {
			key,
			...(item.taskId === undefined ? {} : { taskId: item.taskId }),
			itemIds: [],
			blocksWhat: [],
			since: item.createdAt,
		};
		notice.itemIds.push(item.id);
		for (const entry of item.blocksWhat ?? []) {
			const text = entry.trim();
			if (text && !notice.blocksWhat.includes(text)) notice.blocksWhat.push(text);
		}
		notice.since = Math.min(notice.since, item.createdAt);
		notices.set(key, notice);
	}
	return [...notices.values()].sort((left, right) => left.since - right.since);
}

/**
 * Remembers which notices are showing, so a notice fires once when it appears and again only after
 * it was retracted and came back.
 */
export class AttentionTracker {
	private active = new Set<string>();

	/** Record the current notices and return the ones that just appeared. */
	update(notices: readonly AttentionNotice[]): AttentionNotice[] {
		const appeared = notices.filter((notice) => !this.active.has(notice.key));
		this.active = new Set(notices.map((notice) => notice.key));
		return appeared;
	}

	reset(): void {
		this.active.clear();
	}
}
