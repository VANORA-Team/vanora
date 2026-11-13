import { isValidThinkingLevel } from "../cli/args.ts";
import { APP_NAME } from "../config.ts";
import { AGENT_ROLES, type AgentRole } from "./agent-roles.ts";
import { t } from "./i18n/index.ts";
import type { SourceInfo } from "./source-info.ts";

export { AGENT_ROLES };

export type SlashCommandSource = "extension" | "prompt" | "skill";

export interface SlashCommandInfo {
	name: string;
	description?: string;
	source: SlashCommandSource;
	sourceInfo: SourceInfo;
}

export interface BuiltinSlashCommand {
	name: string;
	description: string;
	argumentHint?: string;
}

export type RolesCommandAction =
	| { kind: "show" }
	| { kind: "model"; value: string }
	| { kind: "thinking"; value: string }
	| { kind: "reset" };

export type ParsedRolesCommand =
	| { kind: "list" }
	| { kind: "role"; role: AgentRole; action: RolesCommandAction }
	| { kind: "error"; message: string };

const ROLES_USAGE = "Usage: /roles [role] [model|thinking] [value|inherit|reset]";

export function parseRolesCommand(args: string): ParsedRolesCommand {
	const tokens = args
		.trim()
		.split(/\s+/)
		.filter((token) => token.length > 0);
	if (tokens.length === 0) return { kind: "list" };

	const role = tokens[0];
	if (!(AGENT_ROLES as readonly string[]).includes(role)) {
		return { kind: "error", message: `Unknown role: ${role}` };
	}

	if (tokens.length === 1) {
		return { kind: "role", role: role as AgentRole, action: { kind: "show" } };
	}

	const action = tokens[1];
	if (action === "reset" && tokens.length === 2) {
		return { kind: "role", role: role as AgentRole, action: { kind: "reset" } };
	}

	if (action === "model" || action === "thinking") {
		if (tokens.length !== 3) {
			const field = action === "model" ? "<provider/model|inherit>" : "<level|inherit>";
			return { kind: "error", message: `Usage: /roles ${role} ${action} ${field}` };
		}
		const value = tokens[2];
		if (action === "thinking" && value !== "inherit" && !isValidThinkingLevel(value)) {
			return { kind: "error", message: `Invalid thinking level: ${value}` };
		}
		return { kind: "role", role: role as AgentRole, action: { kind: action, value } };
	}

	return { kind: "error", message: `Unknown action: ${action}. ${ROLES_USAGE}` };
}

export type ParsedOrchestratorCommand = { kind: "toggle" } | { kind: "set"; enabled: boolean } | { kind: "invalid" };

export function parseOrchestratorCommand(args: string): ParsedOrchestratorCommand {
	const arg = args.trim().toLowerCase();
	if (arg === "") return { kind: "toggle" };
	if (arg === "on") return { kind: "set", enabled: true };
	if (arg === "off") return { kind: "set", enabled: false };
	return { kind: "invalid" };
}

export function formatRoleRow(role: AgentRole, model?: string, thinkingLevel?: string): string {
	return `${role}: model=${model ?? "inherit"}, thinkingLevel=${thinkingLevel ?? "inherit"}`;
}

export function formatRolesTable(entries: Array<{ role: AgentRole; model?: string; thinkingLevel?: string }>): string {
	const rows = AGENT_ROLES.map((role) => {
		const entry = entries.find((candidate) => candidate.role === role);
		return formatRoleRow(role, entry?.model, entry?.thinkingLevel);
	});
	return [...rows, ROLES_USAGE].join("\n");
}

export function getBuiltinSlashCommands(): BuiltinSlashCommand[] {
	return [
		{ name: "settings", description: t("slash.settings") },
		{ name: "model", description: t("slash.model"), argumentHint: "<provider/model>" },
		{ name: "tree", description: t("slash.tree") },
		{ name: "thinking", description: t("slash.thinking"), argumentHint: "<level>" },
		{
			name: "roles",
			description: t("slash.roles"),
			argumentHint: "[role] [model|thinking] [value|inherit|reset]",
		},
		{
			name: "orchestrator",
			description: t("slash.orchestrator"),
			argumentHint: "[on|off]",
		},
		{ name: "scoped-models", description: t("slash.scopedModels") },
		{ name: "export", description: t("slash.export") },
		{ name: "import", description: t("slash.import") },
		{ name: "share", description: t("slash.share") },
		{ name: "bug", description: t("slash.bug"), argumentHint: "<description>" },
		{ name: "copy", description: t("slash.copy") },
		{ name: "name", description: t("slash.name") },
		{ name: "session", description: t("slash.session") },
		{ name: "changelog", description: t("slash.changelog") },
		{ name: "hotkeys", description: t("slash.hotkeys") },
		{ name: "fork", description: t("slash.fork") },
		{ name: "clone", description: t("slash.clone") },
		{ name: "trust", description: t("slash.trust") },
		{ name: "login", description: t("slash.login"), argumentHint: "<provider>" },
		{ name: "logout", description: t("slash.logout") },
		{ name: "new", description: t("slash.new") },
		{ name: "compact", description: t("slash.compact") },
		{ name: "resume", description: t("slash.resume") },
		{ name: "goal", description: t("slash.goal"), argumentHint: "[set] <objective>" },
		{ name: "reload", description: t("slash.reload") },
		{ name: "quit", description: t("slash.quit", { app: APP_NAME }) },
	];
}
