import { Value } from "typebox/value";
import { describe, expect, it } from "vitest";
import {
	AGENT_ROLE_SCHEMAS,
	AGENT_ROLES,
	AgentRoleOrOrchestratorSchema,
	AgentRoleSchema,
} from "../src/core/agent-roles.ts";

describe("shared agent roles", () => {
	it("defines exactly scout, planner, worker, reviewer and lead in order", () => {
		expect([...AGENT_ROLES]).toEqual(["scout", "planner", "worker", "reviewer", "lead"]);
	});

	it("accepts every role and rejects the orchestrator", () => {
		for (const role of AGENT_ROLES) {
			expect(Value.Check(AgentRoleSchema, role), `role ${role}`).toBe(true);
		}
		expect(Value.Check(AgentRoleSchema, "orchestrator")).toBe(false);
		expect(Value.Check(AgentRoleSchema, "intern")).toBe(false);
	});

	it("accepts the orchestrator in addition to every role", () => {
		expect(Value.Check(AgentRoleOrOrchestratorSchema, "orchestrator")).toBe(true);
		for (const role of AGENT_ROLES) {
			expect(Value.Check(AgentRoleOrOrchestratorSchema, role), `role ${role}`).toBe(true);
		}
		expect(Value.Check(AgentRoleOrOrchestratorSchema, "intern")).toBe(false);
	});

	it("has one schema entry per role", () => {
		expect(Object.keys(AGENT_ROLE_SCHEMAS).sort()).toEqual([...AGENT_ROLES].sort());
		expect(Object.keys(AGENT_ROLE_SCHEMAS)).toHaveLength(AGENT_ROLES.length);
		for (const role of AGENT_ROLES) {
			expect(Value.Check(AGENT_ROLE_SCHEMAS[role], role), `schema for ${role}`).toBe(true);
		}
	});
});
