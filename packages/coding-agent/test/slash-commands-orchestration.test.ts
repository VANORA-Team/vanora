import { describe, expect, it } from "vitest";
import { t } from "../src/core/i18n/index.ts";
import { getBuiltinSlashCommands, parseOrchestratorCommand } from "../src/core/slash-commands.ts";

describe("orchestrator slash command", () => {
	describe("built-in command", () => {
		it("registers exactly one orchestrator entry with an argument hint", () => {
			const commands = getBuiltinSlashCommands().filter((command) => command.name === "orchestrator");
			expect(commands).toHaveLength(1);
			expect(commands[0]?.argumentHint).toBe("[on|off]");
			expect(commands[0]?.description).toBe(t("slash.orchestrator"));
			expect(commands[0]?.description.length).toBeGreaterThan(0);
		});
	});

	describe("parseOrchestratorCommand", () => {
		it("toggles for empty and whitespace arguments", () => {
			expect(parseOrchestratorCommand("")).toEqual({ kind: "toggle" });
			expect(parseOrchestratorCommand("   ")).toEqual({ kind: "toggle" });
			expect(parseOrchestratorCommand("\t\n")).toEqual({ kind: "toggle" });
		});

		it("enables for on in any case with surrounding whitespace", () => {
			expect(parseOrchestratorCommand("on")).toEqual({ kind: "set", enabled: true });
			expect(parseOrchestratorCommand("ON")).toEqual({ kind: "set", enabled: true });
			expect(parseOrchestratorCommand(" on ")).toEqual({ kind: "set", enabled: true });
		});

		it("disables for off in any case", () => {
			expect(parseOrchestratorCommand("off")).toEqual({ kind: "set", enabled: false });
			expect(parseOrchestratorCommand("OFF")).toEqual({ kind: "set", enabled: false });
			expect(parseOrchestratorCommand(" off\t")).toEqual({ kind: "set", enabled: false });
		});

		it("rejects unknown arguments and extra tokens", () => {
			expect(parseOrchestratorCommand("status")).toEqual({ kind: "invalid" });
			expect(parseOrchestratorCommand("maybe")).toEqual({ kind: "invalid" });
			expect(parseOrchestratorCommand("on extra")).toEqual({ kind: "invalid" });
			expect(parseOrchestratorCommand("toggle")).toEqual({ kind: "invalid" });
		});
	});
});
