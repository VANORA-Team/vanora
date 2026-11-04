import { describe, expect, it } from "vitest";
import { getBuiltinSlashCommands } from "../src/core/slash-commands.ts";

describe("built-in slash command hints", () => {
	it("does not advertise goal budget arguments", () => {
		expect(getBuiltinSlashCommands().find((command) => command.name === "goal")?.argumentHint).toBe(
			"[set] <objective>",
		);
	});
});
