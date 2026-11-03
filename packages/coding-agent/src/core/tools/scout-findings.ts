import { StringEnum } from "@vanora/ai";
import { Type } from "typebox";
import { type AgentToolResult, defineTool } from "../extensions/types.ts";
import type { ScoutFindingsIdentity, ScoutFindingsStore } from "../scout-findings.ts";

export function createFindingsTool(
	store: ScoutFindingsStore,
	identity: ScoutFindingsIdentity | (() => ScoutFindingsIdentity),
) {
	return defineTool({
		name: "findings",
		label: "Scout findings",
		description:
			"Persist and reuse investigation findings on the current root-session branch. Scouts may write; every role may list, search, and inspect. Keep findings specific, include concrete evidence (file paths, symbols, or reproducible observations), and explicitly mark uncertainty instead of presenting guesses as facts. Records are append-only: use supersedes or conflicts to relate records; never silently replace an earlier finding.",
		exposure: "model-only",
		parameters: Type.Object(
			{
				action: StringEnum(["write", "list", "search", "inspect"] as const),
				topic: Type.Optional(Type.String({ minLength: 1, maxLength: 500 })),
				paths: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 1000 }), { maxItems: 100 })),
				finding: Type.Optional(Type.String({ minLength: 1, maxLength: 16000 })),
				evidence: Type.Optional(Type.Array(Type.String({ minLength: 1, maxLength: 4000 }), { maxItems: 100 })),
				supersedes: Type.Optional(Type.Array(Type.String({ minLength: 1 }), { maxItems: 100 })),
				conflicts: Type.Optional(Type.Array(Type.String({ minLength: 1 }), { maxItems: 100 })),
				query: Type.Optional(Type.String({ minLength: 1, maxLength: 1000 })),
				id: Type.Optional(Type.String({ minLength: 1 })),
				offset: Type.Optional(Type.Integer({ minimum: 0 })),
				limit: Type.Optional(Type.Integer({ minimum: 1, maximum: 50 })),
			},
			{ additionalProperties: false },
		),
		async execute(_id, params, signal): Promise<AgentToolResult<unknown>> {
			signal?.throwIfAborted();
			const caller = typeof identity === "function" ? identity() : identity;
			let result: unknown;
			switch (params.action) {
				case "write":
					if (!params.topic || !params.finding || !params.paths || !params.evidence) {
						throw new Error("write requires topic, paths, finding, and evidence");
					}
					result = store.append(caller, {
						topic: params.topic,
						paths: params.paths,
						finding: params.finding,
						evidence: params.evidence,
						...(params.supersedes ? { supersedes: params.supersedes } : {}),
						...(params.conflicts ? { conflicts: params.conflicts } : {}),
					});
					break;
				case "list":
				case "search": {
					if (params.topic || params.paths || params.finding || params.evidence || params.id)
						throw new Error(`${params.action} does not accept write or inspect fields`);
					if (params.action === "search" && !params.query) throw new Error("search requires query");
					const findings = params.action === "search" ? store.search(caller, params.query!) : store.list(caller);
					const offset = params.offset ?? 0;
					const limit = params.limit ?? 20;
					const page = findings.slice(offset, offset + limit);
					const summary = page.map(
						({
							id,
							topic,
							paths,
							sourceOwnerId,
							sourceBranchId,
							sourceTaskId,
							sourceAgentId,
							sourceAttempt,
							sourceStatus,
							finding,
						}) => ({
							id,
							topic,
							paths,
							sourceOwnerId,
							sourceBranchId,
							sourceTaskId,
							sourceAgentId,
							sourceAttempt,
							sourceStatus,
							preview: finding.slice(0, 500),
						}),
					);
					result = {
						total: findings.length,
						offset,
						limit,
						nextOffset: offset + page.length < findings.length ? offset + page.length : null,
						items: summary,
					};
					break;
				}
				case "inspect":
					if (!params.id) throw new Error("inspect requires id");
					result = store.inspect(caller, params.id);
					break;
			}
			return { content: [{ type: "text", text: JSON.stringify(result ?? null) }], details: result };
		},
	});
}
