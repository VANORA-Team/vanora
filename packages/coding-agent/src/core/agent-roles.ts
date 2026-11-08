import { type TSchema, Type } from "typebox";

export const AGENT_ROLES = ["scout", "planner", "worker", "reviewer", "lead"] as const;

export type AgentRole = (typeof AGENT_ROLES)[number];

export const AGENT_ROLE_SCHEMAS = {
	lead: Type.Literal("lead"),
	scout: Type.Literal("scout"),
	planner: Type.Literal("planner"),
	worker: Type.Literal("worker"),
	reviewer: Type.Literal("reviewer"),
} as const satisfies { readonly [Role in AgentRole]: TSchema };

export const AgentRoleSchema = Type.Union([
	AGENT_ROLE_SCHEMAS.lead,
	AGENT_ROLE_SCHEMAS.scout,
	AGENT_ROLE_SCHEMAS.planner,
	AGENT_ROLE_SCHEMAS.worker,
	AGENT_ROLE_SCHEMAS.reviewer,
]);

export const ORCHESTRATOR_ROLE_SCHEMA = Type.Literal("orchestrator");

export type AgentRoleOrOrchestrator = AgentRole | "orchestrator";

export const AgentRoleOrOrchestratorSchema = Type.Union([
	AGENT_ROLE_SCHEMAS.lead,
	AGENT_ROLE_SCHEMAS.scout,
	AGENT_ROLE_SCHEMAS.planner,
	AGENT_ROLE_SCHEMAS.worker,
	AGENT_ROLE_SCHEMAS.reviewer,
	ORCHESTRATOR_ROLE_SCHEMA,
]);
