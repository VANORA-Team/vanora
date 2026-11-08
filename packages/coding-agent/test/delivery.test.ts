import { describe, expect, it } from "vitest";
import { type DeliverySummary, deliveryBlockers, formatDelivery, uncoveredChanges } from "../src/core/delivery.ts";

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
				"uncovered: src/shared/format.ts",
				"choices:",
				"  candidate/1: 只改按钮",
				"    files: src/ui/footer.ts",
				"  candidate/2: 连带清旧文案",
				"    files: src/ui/footer.ts, src/ui/copy.ts",
				"",
			].join("\n"),
		);
	});

	it("blocks delivery on an unmet check", () => {
		expect(deliveryBlockers(summary)).toEqual(["unmet: 旧文案测试 (exit 1)"]);
	});

	it("does not block when every check passed", () => {
		expect(deliveryBlockers({ checks: [{ claim: "ok", passed: true }], uncoveredFiles: [] })).toEqual([]);
	});
});

describe("uncoveredChanges", () => {
	it("lists changed files the lease never claimed", () => {
		expect(uncoveredChanges(["src/ui/footer.ts"], ["src/ui/footer.ts", "src/shared/format.ts"])).toEqual([
			"src/shared/format.ts",
		]);
	});
});
