import { describe, expect, test } from "vitest";
import { type AttentionItem, AttentionTracker, attentionNotices, CROSS_TASK_NOTICE } from "../src/core/attention.ts";

function item(partial: Partial<AttentionItem> & { id: string }): AttentionItem {
	return {
		taskId: "t-1",
		kind: "question",
		blocking: "task",
		blocksWhat: ["开工"],
		createdAt: 1,
		...partial,
	};
}

describe("attention notices", () => {
	test("a kind outside the whitelist never notifies", () => {
		expect(attentionNotices([item({ id: "p-1", kind: "progress" })], [])).toEqual([]);
		expect(attentionNotices([item({ id: "p-2", kind: undefined })], [])).toEqual([]);
		for (const kind of [
			"expectation",
			"question",
			"plan",
			"blocked",
			"delivery",
			"landing_request",
			"landing_land",
		]) {
			expect(attentionNotices([item({ id: kind, kind })], [])).toHaveLength(1);
		}
	});

	test("only an item that blocks something notifies", () => {
		expect(attentionNotices([item({ id: "p-1", blocksWhat: [] })], [])).toEqual([]);
		expect(attentionNotices([item({ id: "p-2", blocksWhat: undefined })], [])).toEqual([]);
		expect(attentionNotices([item({ id: "p-3", blocksWhat: ["  "] })], [])).toEqual([]);
		expect(attentionNotices([item({ id: "p-4", answer: "yes" })], [])).toEqual([]);
		expect(attentionNotices([item({ id: "p-5" })], [{ taskId: "t-1", working: false }])).toMatchObject([
			{ key: "t-1", itemIds: ["p-5"], blocksWhat: ["开工"] },
		]);
	});

	test("is retracted while the task keeps working, unless the item is global", () => {
		const open = [item({ id: "p-1" })];
		expect(attentionNotices(open, [{ taskId: "t-1", working: true }])).toEqual([]);
		const global = [item({ id: "p-2", blocking: "global" })];
		expect(attentionNotices(global, [{ taskId: "t-1", working: true }])).toHaveLength(1);
		const crossTask = [item({ id: "p-3", taskId: undefined })];
		expect(attentionNotices(crossTask, [{ taskId: "t-1", working: true }])).toMatchObject([
			{ key: CROSS_TASK_NOTICE },
		]);
	});

	test("merges one notice per task", () => {
		const notices = attentionNotices(
			[
				item({ id: "p-1", createdAt: 5, blocksWhat: ["开工"] }),
				item({ id: "p-2", createdAt: 3, kind: "landing_request", blocksWhat: ["合入主线", "开工"] }),
				item({ id: "p-3", taskId: "t-2", createdAt: 9 }),
			],
			[],
		);
		expect(notices).toEqual([
			{ key: "t-1", taskId: "t-1", itemIds: ["p-1", "p-2"], blocksWhat: ["开工", "合入主线"], since: 3 },
			{ key: "t-2", taskId: "t-2", itemIds: ["p-3"], blocksWhat: ["开工"], since: 9 },
		]);
	});

	test("the tracker fires once per appearance and again after a retraction", () => {
		const tracker = new AttentionTracker();
		const blocking = attentionNotices([item({ id: "p-1" })], []);
		expect(tracker.update(blocking).map((notice) => notice.key)).toEqual(["t-1"]);
		expect(tracker.update(blocking)).toEqual([]);
		// The task starts working: the notice is retracted, then reappears when it stops again.
		expect(tracker.update(attentionNotices([item({ id: "p-1" })], [{ taskId: "t-1", working: true }]))).toEqual([]);
		expect(tracker.update(blocking).map((notice) => notice.key)).toEqual(["t-1"]);
	});
});
