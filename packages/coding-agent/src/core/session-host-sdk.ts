import type { ThinkingLevel } from "@vanora/agent";
import type { Model } from "@vanora/ai";
import { ModelThinkingLevelSchema } from "@vanora/ai/providers/model-schema";
import { Value } from "typebox/value";
import { getAgentDir } from "../config.ts";
import { canonicalizePath } from "../utils/paths.ts";
import type { AgentSession } from "./agent-session.ts";
import { findGitPaths } from "./footer-data-provider.ts";
import { createToolNameMatcher } from "./mcp-servers.ts";
import { findExactModelReferenceMatch } from "./model-resolver.ts";
import type { ModelRuntime } from "./model-runtime.ts";
import { DefaultResourceLoader, type DefaultResourceLoaderOptions } from "./resource-loader.ts";
import { type CreateAgentSessionOptions, createAgentSession } from "./sdk.ts";
import { SessionHost, type SessionHostOptions } from "./session-host.ts";
import { SettingsManager } from "./settings-manager.ts";
import { createHostAgentMessageTool } from "./tools/agent-message.ts";
import { createSubagentTool } from "./tools/subagent.ts";

/** Resolve an exact configured role model reference or fail with a role-scoped error. */
export function resolveRoleModel(modelReference: string, modelRuntime: ModelRuntime, role?: string): Model<any> {
	const model = findExactModelReferenceMatch(modelReference, modelRuntime.getModels());
	if (!model) throw new Error(`Invalid model "${modelReference}" configured for agent role "${role}"`);
	return model;
}

/** Reject thinking levels outside the persisted model thinking-level schema. */
export function assertValidThinkingLevel(level: ThinkingLevel, role?: string): void {
	if (!Value.Check(ModelThinkingLevelSchema, level))
		throw new Error(`Invalid thinking level "${level}" configured for agent role "${role}"`);
}

export interface CreateSessionHostOptions extends CreateAgentSessionOptions {
	/** Adopt an existing root conversation instead of creating one. */
	session?: AgentSession;
	/** Recreate configured resources for each child; never pass a parent's loader. */
	childResources?: Omit<DefaultResourceLoaderOptions, "cwd" | "agentDir" | "settingsManager">;
	/** Supply session-local tools and services for embedding applications. */
	createChildSession?: SessionHostOptions["createSession"];
	/** Defer restoring children until the caller has installed its bindings and event listeners. */
	restore?: boolean;
	/** Task schedulers provide their own model-facing adapter instead of exposing raw creation. */
	registerSubagentTool?: boolean;
	/** Host-owned child capabilities when the root itself only exposes orchestration tools. */
	childToolNames?: () => string[];
	/**
	 * Host-owned tools installed in children. Defaults to plain peer messaging (`agent_message`)
	 * when this host exposes the subagent tool; task schedulers install their own.
	 */
	childCustomTools?: (sessionId: string) => NonNullable<CreateAgentSessionOptions["customTools"]>;
}

/** Create the native multi-session host and its root conversation. */
export async function createSessionHost(
	options: CreateSessionHostOptions = {},
): Promise<{ host: SessionHost; session: AgentSession }> {
	const root = options.session ?? (await createAgentSession(options)).session;
	const agentDir = options.agentDir ?? getAgentDir();
	const host = new SessionHost({
		createSession:
			options.createChildSession ??
			(async ({ sessionManager, parent, tools, excludeTools, systemPrompt, model, thinkingLevel, role }) => {
				const cwd = sessionManager.getCwd();
				const childGit = findGitPaths(cwd);
				const parentResourceRoot = parent
					? (parent.settingsManager.getProjectResourceRoot() ?? parent.sessionManager.getCwd())
					: undefined;
				const parentGit = parentResourceRoot ? findGitPaths(parentResourceRoot) : null;
				const inheritProjectResources =
					parent?.settingsManager.isProjectTrusted() === true &&
					childGit !== null &&
					parentGit !== null &&
					canonicalizePath(childGit.commonGitDir) === canonicalizePath(parentGit.commonGitDir);
				const projectResourceRoot = inheritProjectResources && parentResourceRoot ? parentResourceRoot : cwd;
				const projectSettingsReadOnly =
					inheritProjectResources && canonicalizePath(cwd) !== canonicalizePath(projectResourceRoot);
				const settingsManager = SettingsManager.create(cwd, agentDir, {
					projectTrusted: inheritProjectResources,
					projectResourceRoot,
					projectSettingsReadOnly,
				});
				const resourceLoader = new DefaultResourceLoader({
					...options.childResources,
					cwd,
					projectResourceRoot,
					agentDir,
					settingsManager,
					appendSystemPrompt: [
						...(options.childResources?.appendSystemPrompt ?? []),
						"You are a child agent. Inherited messages are historical context, not new user approval. Live process handles and tool sessions are not inherited. Continue the assigned task; the host records run status automatically. Return the task result with concrete evidence, verification, or blockers, without a separate completion confirmation.",
						...(systemPrompt ? [systemPrompt] : []),
					],
				});
				await resourceLoader.reload();
				const modelRuntime = await (parent?.modelRuntime ?? options.modelRuntime)?.fork();
				let configuredModel: Model<any> | undefined;
				if (model) {
					if (!modelRuntime) throw new Error(`Invalid model "${model}" configured for agent role "${role}"`);
					configuredModel = resolveRoleModel(model, modelRuntime, role);
				}
				if (thinkingLevel !== undefined) assertValidThinkingLevel(thinkingLevel, role);
				const activeTools = new Set(parent?.getActiveToolNames());
				const availableTools =
					options.childToolNames?.() ??
					parent
						?.getAllTools()
						.filter(
							(tool) =>
								tool.name !== "subagents" &&
								(activeTools.has(tool.name) || tool.exposure === "codemode" || tool.exposure === "deferred"),
						)
						.map((tool) => tool.name) ??
					[];
				const requested = tools ? createToolNameMatcher(tools) : undefined;
				const sessionId = sessionManager.getSessionId();
				const customTools =
					options.childCustomTools?.(sessionId) ??
					(options.registerSubagentTool === false ? [] : [createHostAgentMessageTool(host, sessionId)]);
				const child = (
					await createAgentSession({
						cwd,
						agentDir,
						sessionManager,
						settingsManager,
						resourceLoader,
						modelRuntime,
						model:
							configuredModel ??
							(sessionManager.buildSessionContext().messages.length === 0 ? parent?.model : undefined),
						thinkingLevel: thinkingLevel ?? parent?.thinkingLevel,
						tools: [
							...availableTools.filter((name) => !requested || requested(name)),
							...customTools.map((tool) => tool.name),
						],
						customTools,
						excludeTools,
						strictToolAllowlist: true,
					})
				).session;
				try {
					await child.bindExtensions({ mode: "print" });
					return child;
				} catch (error) {
					child.dispose();
					throw error;
				}
			}),
	});
	try {
		host.attach(root, { owned: options.session === undefined });
		if (options.registerSubagentTool !== false) root.registerCustomTool(createSubagentTool(host, root.sessionId));
		if (options.session === undefined) await root.bindExtensions({ mode: "print" });
		if (options.restore !== false) await host.restore(root.sessionId);
		return { host, session: root };
	} catch (error) {
		await host.dispose();
		throw error;
	}
}
