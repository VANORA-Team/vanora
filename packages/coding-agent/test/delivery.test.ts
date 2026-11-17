import { describe, expect, it } from "vitest";
import { type DeliverySummary, formatDelivery, uncoveredChanges } from "../src/core/delivery.ts";

const summary: DeliverySummary = {
	checks: [
		{ claim: "e2e 通过", passed: true },
		{ claim: "旧文案测试", passed: false, detail: "exit 1" },
	],
	uncoveredFiles: ["src/shared/format.ts"],
	candidates: [
		{ label: "candidate/1", summary: "只改按钮", files: ["src/ui/footer.ts"], checked: [] },
		{ label: "candidate/2", summary: "连带清旧文案", files: ["src/ui/footer.ts", "src/ui/copy.ts"], checked: [] },
	],
};

describe("delivery", () => {
	it("renders checks, uncovered files and candidate choices", () => {
		expect(formatDelivery(summary)).toBe(
			[
				"checks:",
				"  pass e2e 通过",
				"  FAIL 旧文案测试 — exit 1",
				"outside suggested scope: src/shared/format.ts",
				"choices:",
				"  candidate/1: 只改按钮",
				"    files: src/ui/footer.ts",
				"  candidate/2: 连带清旧文案",
				"    files: src/ui/footer.ts, src/ui/copy.ts",
				"",
			].join("\n"),
		);
	});

	it("discloses messages the task's agents were sent but never read, marking possibly stale ones", () => {
		const text = formatDelivery({
			checks: [],
			uncoveredFiles: [],
			unreadMessages: [
				{ recipient: "lead", kind: "answer", text: "改成支持\nTSV", deliveredAt: "t1", possiblyStale: false },
				{ recipient: "s-2", kind: "peer", text: "entry is line 80", deliveredAt: "t2", possiblyStale: true },
			],
		});
		expect(text).toContain(
			["unread messages:", "  lead answer t1: 改成支持 TSV", "  s-2 peer t2（可能已过期）: entry is line 80"].join(
				"\n",
			),
		);
	});
});

describe("uncoveredChanges", () => {
	it("lists changed files the lease never claimed", () => {
		expect(uncoveredChanges(["src/ui/footer.ts"], ["src/ui/footer.ts", "src/shared/format.ts"])).toEqual([
			"src/shared/format.ts",
		]);
	});
});
