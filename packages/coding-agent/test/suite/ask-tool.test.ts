import { describe, expect, it } from "vitest";
import { createHarness } from "./harness.ts";

describe("ask tool", () => {
	it("is registered and declared without any extension", async () => {
		const harness = await createHarness();
		try {
			expect(harness.session.getAllTools().map((tool) => tool.name)).toContain("ask");
			expect(harness.session.getActiveToolNames()).toContain("ask");
			expect(harness.session.systemPrompt).toContain("- ask:");
		} finally {
			harness.cleanup();
		}
	});

	it("can be disabled with the other built-in tools", async () => {
		const harness = await createHarness({ excludedToolNames: ["ask"] });
		try {
			expect(harness.session.getAllTools().map((tool) => tool.name)).not.toContain("ask");
			expect(harness.session.getActiveToolNames()).not.toContain("ask");
			expect(harness.session.systemPrompt).not.toContain("- ask:");
		} finally {
			harness.cleanup();
		}
	});
});
