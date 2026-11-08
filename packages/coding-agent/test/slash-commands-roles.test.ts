import { describe, expect, it } from "vitest";
import {
	AGENT_ROLES,
	formatRoleRow,
	formatRolesTable,
	getBuiltinSlashCommands,
	parseRolesCommand,
} from "../src/core/slash-commands.ts";

describe("roles slash command", () => {
	describe("built-in command", () => {
		it("lists roles with an argument hint", () => {
			const roles = getBuiltinSlashCommands().find((command) => command.name === "roles");
			expect(roles).toBeDefined();
			expect(roles?.argumentHint).toBe("[role] [model|thinking] [value|inherit|reset]");
			expect(roles?.description).toBe("Set per-role model and thinking level");
		});
	});

	describe("parseRolesCommand", () => {
		it("lists roles for an empty string", () => {
			expect(parseRolesCommand("")).toEqual({ kind: "list" });
			expect(parseRolesCommand("   ")).toEqual({ kind: "list" });
		});

		it("treats only an empty argument string as the interactive flow trigger", () => {
			// Bare `/roles` parses to the list trigger, and the handler opens the flow only when the raw args are blank.
			expect(parseRolesCommand("")).toEqual({ kind: "list" });
			expect(parseRolesCommand(" \t ")).toEqual({ kind: "list" });
			// A non-empty `list` argument is not a role name, so it keeps its previous error behavior.
			expect(parseRolesCommand("list")).toEqual({ kind: "error", message: "Unknown role: list" });
		});

		it("shows a role when only the role is given", () => {
			expect(parseRolesCommand("worker")).toEqual({
				kind: "role",
				role: "worker",
				action: { kind: "show" },
			});
		});

		it("parses a model value", () => {
			expect(parseRolesCommand("worker model anthropic/claude-sonnet")).toEqual({
				kind: "role",
				role: "worker",
				action: { kind: "model", value: "anthropic/claude-sonnet" },
			});
		});

		it("parses model inherit", () => {
			expect(parseRolesCommand("planner model inherit")).toEqual({
				kind: "role",
				role: "planner",
				action: { kind: "model", value: "inherit" },
			});
		});

		it("parses a thinking value", () => {
			expect(parseRolesCommand("scout thinking high")).toEqual({
				kind: "role",
				role: "scout",
				action: { kind: "thinking", value: "high" },
			});
			expect(parseRolesCommand("scout thinking inherit")).toEqual({
				kind: "role",
				role: "scout",
				action: { kind: "thinking", value: "inherit" },
			});
		});

		it("rejects an invalid thinking level", () => {
			expect(parseRolesCommand("scout thinking turbo")).toEqual({
				kind: "error",
				message: "Invalid thinking level: turbo",
			});
		});

		it("rejects a missing value", () => {
			expect(parseRolesCommand("worker model")).toEqual({
				kind: "error",
				message: "Usage: /roles worker model <provider/model|inherit>",
			});
			expect(parseRolesCommand("worker thinking")).toEqual({
				kind: "error",
				message: "Usage: /roles worker thinking <level|inherit>",
			});
		});

		it("rejects an unknown role", () => {
			expect(parseRolesCommand("intern model anthropic/claude-haiku")).toEqual({
				kind: "error",
				message: "Unknown role: intern",
			});
		});

		it("parses reset", () => {
			expect(parseRolesCommand("reviewer reset")).toEqual({
				kind: "role",
				role: "reviewer",
				action: { kind: "reset" },
			});
		});
	});

	describe("formatting", () => {
		it("prints inherit for unset fields", () => {
			expect(formatRoleRow("worker")).toBe("worker: model=inherit, thinkingLevel=inherit");
			expect(formatRoleRow("worker", "anthropic/claude-sonnet", "high")).toBe(
				"worker: model=anthropic/claude-sonnet, thinkingLevel=high",
			);
			expect(formatRoleRow("scout", undefined, "low")).toBe("scout: model=inherit, thinkingLevel=low");
		});

		it("orders table rows scout, planner, worker, reviewer, lead", () => {
			const table = formatRolesTable([
				{ role: "reviewer", model: "reviewer/model" },
				{ role: "worker", thinkingLevel: "high" },
				{ role: "planner", model: "planner/model", thinkingLevel: "xhigh" },
				{ role: "scout", model: "scout/model" },
			]);
			const lines = table.split("\n");
			expect(lines.slice(0, AGENT_ROLES.length).map((line) => line.split(":")[0])).toEqual([...AGENT_ROLES]);
			expect(lines.slice(0, AGENT_ROLES.length)).toEqual([
				"scout: model=scout/model, thinkingLevel=inherit",
				"planner: model=planner/model, thinkingLevel=xhigh",
				"worker: model=inherit, thinkingLevel=high",
				"reviewer: model=reviewer/model, thinkingLevel=inherit",
				"lead: model=inherit, thinkingLevel=inherit",
			]);
			expect(lines[AGENT_ROLES.length]).toBe("Usage: /roles [role] [model|thinking] [value|inherit|reset]");
		});
	});
});
