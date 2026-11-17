/**
 * Interactive mode for the coding agent.
 * Handles TUI rendering and user interaction, delegating business logic to AgentSession.
 */

import * as crypto from "node:crypto";
import * as fs from "node:fs";
import * as os from "node:os";
import * as path from "node:path";
import type { AgentMessage, ThinkingLevel } from "@vanora/agent";
import type { AuthEvent, AuthPrompt } from "@vanora/ai";
import {
	type AssistantMessage,
	type ImageContent,
	isRetryableAssistantError,
	type Message,
	type Model,
	type Usage,
} from "@vanora/ai/compat";
import type {
	AutocompleteItem,
	AutocompleteProvider,
	EditorComponent,
	Keybinding,
	KeyId,
	MarkdownTheme,
	OverlayHandle,
	OverlayOptions,
	SelectItem,
	SlashCommand,
	TuiMainScreenRenderState,
} from "@vanora/tui";
import * as TuiLayouts from "@vanora/tui";
import {
	CombinedAutocompleteProvider,
	type Component,
	Container,
	fuzzyFilter,
	getCapabilities,
	hyperlink,
	isKeyRelease,
	Markdown,
	matchesKey,
	Spacer,
	setCapabilityOverrides,
	setKeybindings,
	type Terminal,
	Text,
	TruncatedText,
	type TUI,
	TuiAltScreen,
	TuiMainScreen,
	type TuiMouseEvent,
	type TuiMouseEventResult,
	VirtualStack,
	visibleWidth,
} from "@vanora/tui";
import { spawn } from "child_process";
import { Value } from "typebox/value";
import {
	APP_NAME,
	APP_TITLE,
	CONFIG_DIR_NAME,
	detectInstallChange,
	getAgentDir,
	getAuthPath,
	getDebugLogPath,
	getDocsPath,
	VERSION,
} from "../../config.ts";
import type { AgentRole } from "../../core/agent-roles.ts";
import { type AgentSession, type AgentSessionEvent, parseSkillBlock } from "../../core/agent-session.ts";
import { type AgentSessionRuntime, SessionImportFileNotFoundError } from "../../core/agent-session-runtime.ts";
import type { AgentSessionRuntimeDiagnostic } from "../../core/agent-session-services.ts";
import { AttentionTracker, attentionNotices } from "../../core/attention.ts";
import {
	CACHE_TTL_MS,
	type CacheMiss,
	collectCacheMisses,
	computeCacheHitRate,
	computeCacheWaste,
	detectCacheMiss,
} from "../../core/cache-stats.ts";
import { formatCacheWarmingStatus, formatCacheWarmingUsage } from "../../core/cache-warmer.ts";
import { findExtensionStackMatches, recordCrash, takeUnnotifiedCrash } from "../../core/crash-log.ts";
import { DEFAULT_THINKING_LEVEL, THINKING_LEVEL_OPTIONS } from "../../core/defaults.ts";
import { notifyDesktop, notifyTaskCompletion } from "../../core/desktop-notification.ts";
import type {
	AskQuestion,
	AutocompleteProviderFactory,
	EditorFactory,
	ExtensionCommandContext,
	ExtensionContext,
	ExtensionRunner,
	ExtensionUIContext,
	ExtensionUIDialogOptions,
	ExtensionWidgetOptions,
	MarkdownTransformer,
	ProjectTrustContext,
	UserBashEventResult,
	WorkingIndicatorOptions,
} from "../../core/extensions/index.ts";
import { FooterDataProvider, type ReadonlyFooterDataProvider } from "../../core/footer-data-provider.ts";
import { statusLine } from "../../core/goal.ts";
import { configureHttpDispatcher, formatHttpIdleTimeoutMs } from "../../core/http-dispatcher.ts";
import { applyLanguageSetting, type LanguageSetting, t, tPlural } from "../../core/i18n/index.ts";
import { type AppKeybinding, KeybindingsManager } from "../../core/keybindings.ts";
import type { McpHttpServerConfig } from "../../core/mcp-servers.ts";
import { createCustomMessage } from "../../core/messages.ts";
import {
	defaultModelPerProvider,
	findExactModelReferenceMatch,
	resolveModelScopeFromModels,
} from "../../core/model-resolver.ts";
import { CredentialSynchronizationError } from "../../core/model-runtime.ts";
import type { Orchestrator } from "../../core/orchestrator.ts";
import { DefaultPackageManager } from "../../core/package-manager.ts";
import { RADIUS_MCP_URL, RADIUS_PROVIDER_ID } from "../../core/radius.ts";
import type { ResourceDiagnostic } from "../../core/resource-loader.ts";
import { formatMissingSessionCwdPrompt, MissingSessionCwdError } from "../../core/session-cwd.ts";
import type { HostedSessionInfo, SessionHost } from "../../core/session-host.ts";
import { ChildSchema, HOST_CHILD } from "../../core/session-host-state.ts";
import {
	type SessionEntry,
	SessionManager,
	sessionEntryToContextMessages,
	type UsageEntry,
} from "../../core/session-manager.ts";
import type { TuiMode } from "../../core/settings-manager.ts";
import {
	AGENT_ROLES,
	formatRoleRow,
	formatRolesTable,
	getBuiltinSlashCommands,
	parseOrchestratorCommand,
	parseRolesCommand,
} from "../../core/slash-commands.ts";
import type { SourceInfo } from "../../core/source-info.ts";
import type { Assignment } from "../../core/task-scheduler.ts";
import { isInstallTelemetryEnabled } from "../../core/telemetry.ts";
import { latestTodos, type TodoItem } from "../../core/todo.ts";
import { ToolExecutionUpdateAccumulator } from "../../core/tool-update-accumulator.ts";
import { withBuiltInRenderers } from "../../core/tools/renderers/index.ts";
import { DEFAULT_MAX_BYTES, type TruncationResult } from "../../core/tools/truncate.ts";
import { hasTrustRequiringProjectResources, ProjectTrustStore } from "../../core/trust-manager.ts";
import { getUsageCostBreakdown } from "../../core/usage-totals.ts";
import { addMcpServerConfig, loadMcpConfig } from "../../extensions/mcp/config.ts";
import { getChangelogPath, getNewEntries, normalizeChangelogLinks, parseChangelog } from "../../utils/changelog.ts";
import { copyToClipboard, readClipboardFilePaths, readClipboardText } from "../../utils/clipboard.ts";
import { extensionForImageMimeType, readClipboardImage } from "../../utils/clipboard-image.ts";
import { parseGitUrl } from "../../utils/git.ts";
import { ensurePngTranscoder } from "../../utils/image-convert.ts";
import { getCwdRelativePath } from "../../utils/paths.ts";
import { killTrackedDetachedChildren } from "../../utils/shell.ts";
import { loadAllHighlightLanguages } from "../../utils/syntax-highlight.ts";
import { ensureTool, type ToolStatus } from "../../utils/tools-manager.ts";
import { getVanoraUserAgent } from "../../utils/vanora-user-agent.ts";
import { checkForNewVanoraVersion, type LatestVanoraRelease } from "../../utils/version-check.ts";
import { reportBug } from "./bug-report.ts";
import type { ChatSearchController } from "./chat-search.ts";
import { createChatViewport, type FocusableTranscriptScrollView } from "./chat-viewport.ts";
import { AgentTranscriptView, planAgentTranscript } from "./components/agent-transcript.ts";
import { ArminComponent } from "./components/armin.ts";
import { createAskPrompt } from "./components/ask-prompt.ts";
import { AssistantMessageComponent } from "./components/assistant-message.ts";
import { BashExecutionComponent } from "./components/bash-execution.ts";
import { BranchSummaryMessageComponent } from "./components/branch-summary-message.ts";
import { CompactionSummaryMessageComponent } from "./components/compaction-summary-message.ts";
import { CustomEditor } from "./components/custom-editor.ts";
import { CustomEntryComponent } from "./components/custom-entry.ts";
import { CustomMessageComponent } from "./components/custom-message.ts";
import { DynamicBorder } from "./components/dynamic-border.ts";
import { EarendilAnnouncementComponent } from "./components/earendil-announcement.ts";
import { playArmin3d, playVanoraLogo3d } from "./components/easter-egg-3d.lazy.ts";
import { formatExitBanner } from "./components/exit-banner.ts";
import { ExtensionEditorComponent } from "./components/extension-editor.ts";
import { ExtensionInputComponent } from "./components/extension-input.ts";
import { ExtensionSelectorComponent } from "./components/extension-selector.ts";
import { FooterComponent, formatTokens } from "./components/footer.ts";
import { formatKeyText, keyDisplayText, keyHint, keyText, rawKeyHint } from "./components/keybinding-hints.ts";
import { LoginDialogComponent } from "./components/login-dialog.ts";
import { createMermaidMarkdownTransformer } from "./components/mermaid.ts";
import { ModelSelectorComponent } from "./components/model-selector.ts";
import {
	type AuthSelectorProvider,
	formatAuthSelectorProviderStatus,
	formatAuthSelectorProviderType,
	OAuthSelectorComponent,
} from "./components/oauth-selector.ts";
import {
	type OrchestratorPanelAgent,
	OrchestratorPanelComponent,
	type OrchestratorPanelHealth,
	type OrchestratorPanelMetrics,
	type OrchestratorPanelStatus,
	type OrchestratorPanelTask,
	type OrchestratorPanelWorktreeControls,
} from "./components/orchestrator-panel.ts";
import {
	createPendingWindow,
	createPendingWindowState,
	groupPendingDecisions,
	type PendingWindowComponent,
	type PendingWindowQuestion,
	type PendingWindowTask,
} from "./components/pending-window.ts";
import { PromptInput } from "./components/prompt-input.ts";
import { createLoginMenuSelector } from "./components/radius-login-selector.ts";
import { ScopedModelsSelectorComponent } from "./components/scoped-models-selector.ts";
import { SessionSelectorComponent } from "./components/session-selector.ts";
import { SettingsSelectorComponent } from "./components/settings-selector.ts";
import { SelectSubmenu } from "./components/settings-submenu.ts";
import { SkillInvocationMessageComponent } from "./components/skill-invocation-message.ts";
import {
	BranchSummaryStatusIndicator,
	CompactionStatusIndicator,
	IdleStatus,
	RetryStatusIndicator,
	type StatusIndicator,
	WorkingStatusIndicator,
} from "./components/status-indicator.ts";
import { ThemedText } from "./components/themed-text.ts";
import { ThinkingSelectorComponent } from "./components/thinking-selector.ts";
import { ToolExecutionComponent } from "./components/tool-execution.ts";
import { TranscriptHost } from "./components/transcript-host.ts";
import { TreeSelectorComponent } from "./components/tree-selector.ts";
import { TrustSelectorComponent } from "./components/trust-selector.ts";
import { UserMessageComponent } from "./components/user-message.ts";
import { UserMessageSelectorComponent } from "./components/user-message-selector.ts";
import {
	VANORA_MARK_HEIGHT,
	VANORA_MARK_WIDTH,
	vanoraMarkLines,
	vanoraWordmark,
	vanoraWordmarkTail,
} from "./components/vanora-logo.ts";
import { WelcomeScreen } from "./components/welcome-screen.ts";
import { editInExternalEditor } from "./external-editor.ts";
import type { InputPane } from "./input-pane.ts";
import { refreshModelCatalogs } from "./model-catalog-refresh.ts";
import { getDistinctModelName, getModelSearchText } from "./model-search.ts";
import { setWorktreeNameResolver, worktreeDisplayName } from "./orchestration-activity.ts";
import {
	formatAgentMessageLine,
	isAgentMessage,
	isCompactOrchestrationTool,
	isHiddenOrchestrationMessage,
	isHiddenOrchestrationTool,
} from "./orchestrator-chat.ts";
import { type BlockedStatus, ProgramStatusReporter } from "./program-status-reporter.ts";
import { shareSession } from "./session-share.ts";
import {
	getAvailableThemes,
	getAvailableThemesWithPaths,
	getEditorTheme,
	getMarkdownTheme,
	getThemeByName,
	onThemeChange,
	SYSTEM_THEME_NAME,
	setRegisteredThemes,
	stopThemeWatcher,
	Theme,
	type ThemeColor,
	theme,
} from "./theme/theme.ts";
import { InteractiveThemeController } from "./theme/theme-controller.ts";
import { createInteractiveTui, createInteractiveTuiReference } from "./tui-renderer.ts";

export { createInteractiveTui, createInteractiveTuiReference } from "./tui-renderer.ts";

/** Interface for components that can be expanded/collapsed */
interface Expandable {
	setExpanded(expanded: boolean): void;
}

interface ActiveEditor extends EditorComponent {
	getCursor?(): { line: number; col: number };
}

interface WorkingStatusEditor extends EditorComponent {
	readonly embedWorkingStatus: boolean;
	setWorkingStatusIndicator(indicator: StatusIndicator | undefined): void;
}

function isEmbeddedStatus(editor: EditorComponent): editor is WorkingStatusEditor {
	return (
		"embedWorkingStatus" in editor &&
		editor.embedWorkingStatus === true &&
		"setWorkingStatusIndicator" in editor &&
		typeof editor.setWorkingStatusIndicator === "function"
	);
}

function isExpandable(obj: unknown): obj is Expandable {
	return typeof obj === "object" && obj !== null && "setExpanded" in obj && typeof obj.setExpanded === "function";
}

class ExpandableText extends ThemedText implements Expandable {
	private readonly state: { expanded: boolean };

	constructor(
		getCollapsedText: () => string,
		getExpandedText: () => string,
		expanded = false,
		paddingX = 0,
		paddingY = 0,
	) {
		const state = { expanded };
		super(() => (state.expanded ? getExpandedText() : getCollapsedText()), paddingX, paddingY);
		this.state = state;
	}

	setExpanded(expanded: boolean): void {
		this.state.expanded = expanded;
		this.invalidate();
	}
}

/** The built-in header. Clicking the logo plays the fullscreen animation. */
class BuiltInHeader extends ExpandableText {
	onLogoClick: ((column: number, row: number) => void) | undefined;

	handleMouse(event: TuiMouseEvent): TuiMouseEventResult | undefined {
		if (
			event.type !== "click" ||
			event.y < 0 ||
			event.y >= VANORA_MARK_HEIGHT ||
			event.x < 1 ||
			event.x > VANORA_MARK_WIDTH ||
			!this.onLogoClick
		)
			return undefined;
		this.onLogoClick(event.screenX - event.x + 1, event.screenY - event.y);
		return { handled: true };
	}
}

type ExtensionDialogComponent = Component & { dispose?(): void };

type CompactionQueuedMessage = {
	text: string;
	mode: "steer" | "followUp";
};

type CompactionCostNotice = {
	type: "compaction_cost";
	kind: "compaction" | "branch_summary";
	usage: Usage;
};

type RenderSessionItem = AgentMessage | Extract<SessionEntry, { type: "custom" | "usage" }> | CompactionCostNotice;

function isCustomSessionEntry(item: RenderSessionItem): item is Extract<SessionEntry, { type: "custom" }> {
	return "type" in item && item.type === "custom";
}

function isCompactionCostNotice(item: RenderSessionItem): item is CompactionCostNotice {
	return "type" in item && item.type === "compaction_cost";
}

function isUsageSessionEntry(item: RenderSessionItem): item is Extract<SessionEntry, { type: "usage" }> {
	return "type" in item && item.type === "usage";
}

/** Chat children plus the tool rows nested inside assistant message blocks. */
function* chatComponents(container: Container): Generator<Component> {
	for (const child of container.children) {
		yield child;
		if (child instanceof AssistantMessageComponent) yield* child.toolComponents;
	}
}

// EIO: tty reads/ioctls from an orphaned background process group, or writes after hangup.
// ENOTTY: the tty was revoked (macOS) and stdin is no longer a terminal.
const DEAD_TERMINAL_ERROR_CODES = new Set(["EIO", "EPIPE", "ENOTCONN", "ENOTTY"]);

/** Sentinel value for a role field that inherits the session default. */
const INHERIT_VALUE = "__inherit__";

/** Built-in command that toggles orchestration; kept in code so catalog values stay clean. */
const ORCHESTRATOR_COMMAND = "/orchestrator";

function describeRoleConfig(config: { model?: string; thinkingLevel?: ThinkingLevel } | undefined): string {
	const model = config?.model ?? t("roles.inherit");
	const thinkingLevel = config?.thinkingLevel ?? t("roles.inherit");
	return `model=${model}, thinkingLevel=${thinkingLevel}`;
}

function isDeadTerminalError(error: unknown): boolean {
	if (!error || typeof error !== "object" || !("code" in error)) {
		return false;
	}
	const code = (error as NodeJS.ErrnoException).code;
	return code !== undefined && DEAD_TERMINAL_ERROR_CODES.has(code);
}

export function formatCrashExtensionHint(extensionMatches: readonly string[] | undefined): string | undefined {
	const matches = Array.isArray(extensionMatches)
		? extensionMatches.filter((match): match is string => typeof match === "string" && match.length > 0)
		: [];
	if (matches.length === 0) return undefined;
	const quoted = matches.map((match) => `\`${match}\``);
	const labels =
		quoted.length === 1
			? quoted[0]
			: quoted.length === 2
				? quoted.join(" and ")
				: `${quoted.slice(0, -1).join(", ")}, and ${quoted[quoted.length - 1]}`;
	const noun = matches.length === 1 ? t("common.extension") : t("common.extensions");
	const pronoun = matches.length === 1 ? t("common.extensionPronoun") : t("common.extensionsPronoun");
	return t("warning.extensionStack", {
		noun,
		labels,
		pronoun,
		config: `${APP_NAME} config`,
		noExtensions: `${APP_NAME} -ne`,
	});
}

function isAnthropicSubscriptionAuthKey(apiKey: string | undefined): boolean {
	return typeof apiKey === "string" && apiKey.startsWith("sk-ant-oat");
}

/**
 * Resolve a task's child session, tolerating tasks the scheduler has already dropped. Callers that
 * already know the task's agentId pass it as the optional third argument to skip the scheduler scan.
 */
function findTaskSession(
	orchestrator: Orchestrator | undefined,
	taskId: string,
	agentId?: string,
): AgentSession | undefined {
	if (!orchestrator) return undefined;
	const resolvedAgentId = agentId ?? orchestrator.scheduler.list().find((item) => item.id === taskId)?.agentId;
	if (!resolvedAgentId) return undefined;
	try {
		return orchestrator.scheduler.host.session(resolvedAgentId);
	} catch {
		return undefined;
	}
}

/**
 * The assignment status a plain child shows. Execution names exist in Assignment["status"] verbatim;
 * an idle execution only says whether its last run completed, so it maps to completed or created.
 * A non-completed idle result stays neutral: it is not a scheduler failure.
 */
function plainChildStatus(child: HostedSessionInfo): Assignment["status"] {
	if (child.execution !== "idle") return child.execution;
	if (!child.result) return "created";
	return child.result.status === "completed" ? "completed" : "created";
}

/** The first user message as one trimmed line, short enough for a sidebar row. */
function firstUserMessageLine(entries: readonly SessionEntry[]): string | undefined {
	for (const entry of entries) {
		if (entry.type !== "message" || entry.message.role !== "user") continue;
		const content = entry.message.content;
		const text =
			typeof content === "string"
				? content
				: content
						.filter(
							(part): part is { type: "text"; text: string } =>
								part.type === "text" && typeof part.text === "string",
						)
						.map((part) => part.text)
						.join(" ");
		const line = text.replace(/\s+/g, " ").trim();
		if (line) return line.length > 60 ? `${line.slice(0, 59)}…` : line;
	}
	return undefined;
}

/** A session's own name, then its first user message, then the caller's fallback. */
function sessionLabel(manager: SessionManager, fallback: string): string {
	return manager.getSessionName() || firstUserMessageLine(manager.getBranch()) || fallback;
}

/** Open a closed child's persisted session from the parent's HOST_CHILD reference; read-only. */
function findPersistedChildTranscript(parent: SessionManager, childId: string): SessionManager | undefined {
	try {
		const reference = parent
			.getEntries()
			.findLast(
				(entry) =>
					entry.type === "custom" &&
					entry.customType === HOST_CHILD &&
					Value.Check(ChildSchema, entry.data) &&
					entry.data.id === childId,
			);
		if (reference?.type !== "custom" || !Value.Check(ChildSchema, reference.data)) return undefined;
		const manager = SessionManager.open(reference.data.path);
		return manager.getSessionId() === childId ? manager : undefined;
	} catch {
		return undefined;
	}
}

/** Resolve a task session for transcript display only; never reopen a closed session runtime. */
function findTaskTranscriptManager(
	orchestrator: Orchestrator | undefined,
	taskId: string,
	parentSession: SessionManager,
	agentId?: string,
): SessionManager | undefined {
	if (!orchestrator) return undefined;
	const resolvedAgentId = agentId ?? orchestrator.scheduler.list().find((item) => item.id === taskId)?.agentId;
	if (!resolvedAgentId) return undefined;
	const session = findTaskSession(orchestrator, taskId, resolvedAgentId);
	if (session) {
		try {
			if (!orchestrator.scheduler.host.inspect(resolvedAgentId).closed) return session.sessionManager;
		} catch {
			// The persisted child reference below is the read-only fallback.
		}
	}
	return findPersistedChildTranscript(parentSession, resolvedAgentId);
}

function isUnknownModel(model: Model<any> | undefined): boolean {
	return !!model && model.provider === "unknown" && model.id === "unknown" && model.api === "unknown";
}

function quoteIfNeeded(value: string): string {
	if (value.length > 0 && !/[^a-zA-Z0-9_\-./~:@]/.test(value)) {
		return value;
	}
	return `'${value.replace(/'/g, `'\\''`)}'`;
}

export function formatResumeCommand(sessionManager: SessionManager): string | undefined {
	if (!sessionManager.isPersisted()) return undefined;

	const sessionFile = sessionManager.getSessionFile();
	if (!sessionFile || !fs.existsSync(sessionFile)) return undefined;

	const args = [APP_NAME];
	if (!sessionManager.usesDefaultSessionDir()) {
		args.push("--session-dir", quoteIfNeeded(sessionManager.getSessionDir()));
	}
	args.push("--session", sessionManager.getSessionId());
	return args.join(" ");
}

function hasDefaultModelProvider(providerId: string): providerId is keyof typeof defaultModelPerProvider {
	return providerId in defaultModelPerProvider;
}

function llamaCppPostLoginGuidance(actionLabel: string, loadedModelCount: number): string {
	return loadedModelCount === 0
		? t("auth.llamaNoModels", { action: actionLabel })
		: t("auth.llamaSelect", { action: actionLabel });
}

type LoginProviderCompletionOption = {
	id: string;
	name: string;
	authTypes: AuthSelectorProvider["authType"][];
	subscription?: boolean;
};

const AUTH_TYPE_ORDER = { oauth: 0, api_key: 1 } satisfies Record<AuthSelectorProvider["authType"], number>;

function createFuzzyAutocompleteItems<T>(
	items: T[],
	prefix: string,
	getSearchText: (item: T) => string,
	toAutocompleteItem: (item: T) => AutocompleteItem,
): AutocompleteItem[] | null {
	const filtered = fuzzyFilter(items, prefix, getSearchText);
	if (filtered.length === 0) return null;
	return filtered.map(toAutocompleteItem);
}

function getLoginProviderCompletionOptions(
	providerOptions: readonly AuthSelectorProvider[],
): LoginProviderCompletionOption[] {
	const byId = new Map<string, LoginProviderCompletionOption>();
	for (const provider of providerOptions) {
		const existing = byId.get(provider.id);
		if (existing) {
			if (!existing.authTypes.includes(provider.authType)) {
				existing.authTypes.push(provider.authType);
				existing.authTypes.sort((a, b) => AUTH_TYPE_ORDER[a] - AUTH_TYPE_ORDER[b]);
			}
			continue;
		}
		byId.set(provider.id, {
			id: provider.id,
			name: provider.name,
			authTypes: [provider.authType],
			subscription: provider.subscription,
		});
	}
	return Array.from(byId.values()).sort((a, b) => a.name.localeCompare(b.name));
}

function getLoginProviderSearchText(provider: LoginProviderCompletionOption): string {
	const authTypes = provider.authTypes
		.map((authType) => `${authType} ${formatAuthSelectorProviderType(authType, provider.subscription)}`)
		.join(" ");
	return `${provider.id} ${provider.name} ${authTypes}`;
}

function formatLoginProviderCompletionDescription(provider: LoginProviderCompletionOption): string {
	const authTypes = provider.authTypes
		.map((authType) => formatAuthSelectorProviderType(authType, provider.subscription))
		.join("/");
	return provider.name === provider.id ? authTypes : `${provider.name} · ${authTypes}`;
}

/**
 * Options for InteractiveMode initialization.
 */
export interface InteractiveModeOptions {
	/** Providers that were migrated to auth.json (shows warning) */
	migratedProviders?: string[];
	/** Diagnostics collected before the interactive TUI was initialized. */
	startupDiagnostics?: AgentSessionRuntimeDiagnostic[];
	/** Warning message if session model couldn't be restored */
	modelFallbackMessage?: string;
	/** Cwd to trust after reload if it gained a .pi directory during this implicitly trusted session. */
	autoTrustOnReloadCwd?: string;
	/** Initial message to send on startup (can include @file content) */
	initialMessage?: string;
	/** Images to attach to the initial message */
	initialImages?: ImageContent[];
	/** Additional messages to send after the initial message */
	initialMessages?: string[];
	/** Force verbose startup (overrides quietStartup setting) */
	verbose?: boolean;
	/** TUI layout mode. */
	tuiMode?: TuiMode;
	/** Initial interactive theme setting for this invocation. */
	initialThemeSetting?: string;
	/** UI language override for this invocation (--lang). */
	language?: LanguageSetting;
	/** Terminal implementation. Defaults to the current process terminal. */
	terminal?: Terminal;
}

export class InteractiveMode {
	private runtimeHost: AgentSessionRuntime;
	private renderer: TuiMainScreen | TuiAltScreen;
	private ui: TUI;
	private mainScreenRenderState: TuiMainScreenRenderState | undefined;
	private loadedResourcesContainer: Container;
	private chatContainer: Container;
	private transcriptHost: TranscriptHost;
	private documentContainer: Container;
	private transcriptScrollView: FocusableTranscriptScrollView | undefined;
	private inputPane: InputPane | undefined;
	private chatSearch: ChatSearchController | undefined;
	private chatSearchOverlay: OverlayHandle | undefined;
	private fullscreenLayoutRoot: Component | undefined;
	private pendingMessagesContainer: Container;
	private statusContainer: Container;
	private defaultEditor: CustomEditor;
	private editor: ActiveEditor;
	private editorComponentFactory: EditorFactory | undefined;
	private autocompleteProvider: AutocompleteProvider | undefined;
	private autocompleteProviderWrappers: AutocompleteProviderFactory[] = [];
	private fdPath: string | undefined;
	private editorContainer: Container;
	private activeSelectorToken?: object;
	private activeSelectorDispose?: () => void;
	private footer: FooterComponent;
	private footerContainer: Container;
	private footerDataProvider: FooterDataProvider;
	// Stored so the same manager can be injected into custom editors, selectors, and extension UI.
	private keybindings: KeybindingsManager;
	private version: string;
	private isInitialized = false;
	private onInputCallback?: (text: string) => void;
	private pendingUserInputs: string[] = [];
	private activeStatusIndicator: StatusIndicator | undefined = undefined;
	private activeWorkingIndicatorEmbedded = false;
	private readonly idleStatus = new IdleStatus();
	private workingMessage: string | undefined = undefined;
	private workingVisible = true;
	private workingIndicatorOptions: WorkingIndicatorOptions | undefined = undefined;
	private hiddenThinkingLabelOverride: string | undefined;
	private get defaultWorkingMessage(): string {
		return t("status.working");
	}
	private get defaultHiddenThinkingLabel(): string {
		return t("status.thinkingPlaceholder");
	}
	private get hiddenThinkingLabel(): string {
		return this.hiddenThinkingLabelOverride ?? this.defaultHiddenThinkingLabel;
	}

	private lastSigintTime = 0;
	private lastEscapeTime = 0;
	private changelogMarkdown: string | undefined = undefined;
	private startupNoticesShown = false;
	private anthropicSubscriptionWarningShown = false;

	// Status line tracking (for mutating immediately-sequential status updates)
	private lastStatusSpacer: Spacer | undefined = undefined;
	private lastStatusText: ThemedText | undefined = undefined;
	private lastStatusMessage = "";
	private managedToolStatusStarted = false;

	// Streaming message tracking
	private streamingComponent: AssistantMessageComponent | undefined = undefined;
	/** The assistant block that owns tool calls until the next assistant message starts. */
	private activeAssistantBlock: AssistantMessageComponent | undefined = undefined;
	private streamingMessage: AssistantMessage | undefined = undefined;

	// Tool execution tracking: toolCallId -> component
	private pendingTools = new Map<string, ToolExecutionComponent>();
	private readonly toolUpdateAccumulator = new ToolExecutionUpdateAccumulator({ maxTextChars: DEFAULT_MAX_BYTES });

	// Tool output expansion state
	private toolOutputExpanded = false;

	// Thinking block visibility state
	private hideThinkingBlock = false;
	private outputPad = 1;
	private readonly mermaidMarkdownTransformer: MarkdownTransformer = createMermaidMarkdownTransformer({
		getMode: () => this.settingsManager.getMermaidRenderingMode(),
		theme,
	});

	// Skill commands: command name -> skill file path
	private skillCommands = new Map<string, string>();

	// Agent subscription unsubscribe function
	private unsubscribe?: () => void;
	private unsubscribeResize?: () => void;
	private unsubscribeFocusInput?: () => void;
	private terminalFocused = true;
	private signalCleanupHandlers: Array<() => void> = [];

	// Track if editor is in bash mode (text starts with !)
	private isBashMode = false;

	// Track current bash execution component
	private bashComponent: BashExecutionComponent | undefined = undefined;

	// Track pending bash components (shown in pending area, moved to chat on submit)
	private pendingBashComponents: BashExecutionComponent[] = [];

	// Auto-compaction state
	private autoCompactionEscapeHandler?: () => void;

	// Auto-retry state
	private retryEscapeHandler?: () => void;

	// Messages queued while compaction is running
	private compactionQueuedMessages: CompactionQueuedMessage[] = [];

	// Shutdown state
	private shutdownRequested = false;

	/** Reports working, blocked, done, and error states to terminals that support OSC 7501. */
	private readonly programStatus = new ProgramStatusReporter(
		() => this.ui.terminal,
		() => this.sessionManager.getSessionName(),
	);

	/** The `/bug` hint is shown at most once per session so error output stays readable. */
	private bugReportHintShown = false;
	private installChangeWarningShown = false;

	// Extension UI state
	// Extension dialogs shown in the editor slot (select, confirm, input, editor, inline custom).
	// The last entry is visible; see pushExtensionDialog().
	private extensionDialogs: Array<{
		component: ExtensionDialogComponent;
		blocked: BlockedStatus | undefined;
		coexist?: boolean;
	}> = [];
	private extensionTerminalInputSubscriptions = new Set<{
		handler: (data: string) => { consume?: boolean; data?: string } | undefined;
		unsubscribe: () => void;
	}>();

	// Extension widgets (components rendered above/below the editor)
	private extensionWidgetsAbove = new Map<string, Component & { dispose?(): void }>();
	private extensionWidgetsBelow = new Map<string, Component & { dispose?(): void }>();
	private widgetContainerAbove!: Container;
	private widgetContainerBelow!: Container;

	// Custom footer from extension (undefined = use built-in footer)
	private customFooter: (Component & { dispose?(): void }) | undefined = undefined;

	// Header container that holds the built-in or custom header
	private headerContainer: Container;

	// Landing page and orchestration side panel
	private welcomeScreen: WelcomeScreen | undefined;
	private orchestratorPanel: OrchestratorPanelComponent | undefined;
	private agentView: { taskId: string; sessionId?: string; view: AgentTranscriptView } | undefined;
	/** The pending-decision view while it is shown in the conversation pane. */
	private pendingView: PendingWindowComponent | undefined;
	/** Pending view state (selection, drafts, previous answers) that outlives every open of the view. */
	private readonly pendingWindowState = createPendingWindowState();
	/** Which task notices already reached the user, so each fires once per appearance. */
	private readonly attentionTracker = new AttentionTracker();
	private orchestratorPanelUnsubscribes: Array<() => void> = [];
	private orchestratorPanelRefreshTimer: ReturnType<typeof setTimeout> | undefined;
	private pendingViewRefreshTimer: ReturnType<typeof setTimeout> | undefined;
	/** The panel's session-host subscription, which outlives a bind while the same host stays current. */
	private orchestratorPanelHostUnsubscribe: (() => void) | undefined;
	/** Set once a conversation message is rendered; the landing page is shown until then. */
	private conversationStarted = false;
	private submittedUserMessage: UserMessageComponent | undefined;
	private readonly messageTerminalColumns = () => (this.ui.mode === "fullscreen" ? this.ui.terminal.columns : 0);
	private readonly showMessageBlock = () => this.ui.mode === "fullscreen";
	private sidebarEnabled = true;
	/** The panel is only shown above this terminal width; narrower terminals fall back to the session selector. */
	private readonly sidebarMinTerminalWidth = 100;
	// Cache hit-rate memo for the sidebar metrics. `currentSessionMetrics()` runs on every panel render
	// (setMetricsProvider below), and the underlying token totals need a full entry scan, so cache the
	// rate and recompute only when the branch version changes (any append or leaf switch).
	private _cacheHitRateVersion = "";
	private _cacheHitRate: number | undefined;
	/** Todo lists only change when a session branch changes; avoid rescanning unchanged branches. */
	private readonly todoSnapshotCache = new WeakMap<SessionManager, { version: string; todos: TodoItem[] }>();

	// Built-in header (logo + keybinding hints + changelog)
	private builtInHeader: Component | undefined = undefined;

	// Custom header from extension (undefined = use built-in header)
	private customHeader: (Component & { dispose?(): void }) | undefined = undefined;

	private options: InteractiveModeOptions;
	private readonly onRightClickPaste = (): void => {
		void this.handleRightClickPaste();
	};
	private autoTrustOnReloadCwd: string | undefined;
	private themeController: InteractiveThemeController;

	// Convenience accessors
	private get session(): AgentSession {
		return this.runtimeHost.session;
	}
	private get agent() {
		return this.session.agent;
	}
	private get sessionManager() {
		return this.session.sessionManager;
	}
	private get settingsManager() {
		return this.session.settingsManager;
	}

	constructor(runtimeHost: AgentSessionRuntime, options: InteractiveModeOptions = {}) {
		this.runtimeHost = runtimeHost;
		applyLanguageSetting(options.language ?? this.settingsManager.getLanguage());
		setCapabilityOverrides(this.settingsManager.getTerminalCapabilityOverrides());
		const tuiMode = options.tuiMode ?? this.settingsManager.getTuiMode();
		this.options = { ...options, tuiMode };
		this.autoTrustOnReloadCwd = options.autoTrustOnReloadCwd;
		this.runtimeHost.setBeforeSessionInvalidate(() => {
			this.resetExtensionUI();
		});
		this.runtimeHost.setRebindSession(async () => {
			await this.rebindCurrentSession({ renderBeforeBind: true });
			this.themeController.applyFromSettings();
		});
		this.version = VERSION;
		this.renderer = createInteractiveTui({
			tuiMode,
			showHardwareCursor: this.settingsManager.getShowHardwareCursor(),
			logDirectory: getAgentDir(),
			terminal: options.terminal,
			onRightClickPaste: this.onRightClickPaste,
			fullscreenCopyOnSelect: this.settingsManager.getFullscreenCopyOnSelect(),
			fullscreenWheelScrollLines: this.settingsManager.getFullscreenWheelScrollLines(),
		});
		this.ui = createInteractiveTuiReference(() => this.renderer);
		this.ui.setClearOnShrink(this.settingsManager.getClearOnShrink());
		this.headerContainer = new Container();
		this.loadedResourcesContainer = new Container();
		this.chatContainer = new VirtualStack();
		this.transcriptHost = new TranscriptHost(this.chatContainer);
		this.documentContainer = new VirtualStack();
		this.documentContainer.addChild(this.headerContainer);
		this.documentContainer.addChild(this.loadedResourcesContainer);
		this.documentContainer.addChild(this.transcriptHost);
		this.pendingMessagesContainer = new Container();
		this.statusContainer = new Container();
		this.widgetContainerAbove = new Container();
		this.widgetContainerBelow = new Container();
		this.keybindings = KeybindingsManager.create();
		setKeybindings(this.keybindings);
		const editorPaddingX = this.settingsManager.getEditorPaddingX();
		const autocompleteMaxVisible = this.settingsManager.getAutocompleteMaxVisible();
		this.defaultEditor = new CustomEditor(this.ui, getEditorTheme(), this.keybindings, {
			paddingX: editorPaddingX,
			autocompleteMaxVisible,
			bordered: tuiMode === "regular",
			embedWorkingStatus: true,
		});
		this.editor = this.defaultEditor;
		this.configureEditorSelection(this.defaultEditor);
		this.editorContainer = new Container();
		this.editorContainer.addChild(this.editor as Component);
		this.footerDataProvider = new FooterDataProvider(this.sessionManager.getCwd());
		this.footer = new FooterComponent(this.session, this.footerDataProvider);
		this.footer.setAutoCompactEnabled(this.session.autoCompactionEnabled);
		this.footerContainer = new Container();
		this.footerContainer.addChild(this.footer);

		// Load hide thinking block setting
		this.hideThinkingBlock = this.settingsManager.getHideThinkingBlock();
		this.outputPad = this.settingsManager.getOutputPad();

		// Register themes from resource loader and initialize
		setRegisteredThemes(this.session.resourceLoader.getThemes().themes);
		this.themeController = new InteractiveThemeController(this.ui, {
			getSettingsManager: () => this.settingsManager,
			showError: (message) => this.showError(message),
			onChanged: () => this.updateEditorBorderColor(),
			initialThemeSetting: options.initialThemeSetting,
		});
	}

	private configureEditorSelection(editor: EditorComponent): void {
		editor.setTextSelectionServices?.({
			// The editor copies through the renderer's clipboard path, which flashes the result, so the
			// real outcome has to travel back: `true`, an error message, or `false`.
			copy: (text) =>
				this.renderer instanceof TuiAltScreen ? this.renderer.copyTextToClipboard(text) : Promise.resolve(false),
			copyOnSelect: () => this.renderer instanceof TuiAltScreen && this.renderer.getCopyOnSelect(),
			onStart: () => this.inputPane?.selection.clear(),
		});
	}

	private getAutocompleteSourceTag(sourceInfo?: SourceInfo): string | undefined {
		// Built-in extension commands are untagged, like built-in commands.
		if (!sourceInfo || sourceInfo.source === "builtin") {
			return undefined;
		}

		const scopePrefix = sourceInfo.scope === "user" ? "u" : sourceInfo.scope === "project" ? "p" : "t";
		const source = sourceInfo.source.trim();

		if (source === "auto" || source === "local" || source === "cli") {
			return scopePrefix;
		}

		if (source.startsWith("npm:")) {
			return `${scopePrefix}:${source}`;
		}

		const gitSource = parseGitUrl(source);
		if (gitSource) {
			const ref = gitSource.ref ? `@${gitSource.ref}` : "";
			return `${scopePrefix}:git:${gitSource.host}/${gitSource.path}${ref}`;
		}

		return scopePrefix;
	}

	private prefixAutocompleteDescription(description: string | undefined, sourceInfo?: SourceInfo): string | undefined {
		const sourceTag = this.getAutocompleteSourceTag(sourceInfo);
		if (!sourceTag) {
			return description;
		}
		return description ? `[${sourceTag}] ${description}` : `[${sourceTag}]`;
	}

	private getBuiltInCommandConflictDiagnostics(extensionRunner: ExtensionRunner): ResourceDiagnostic[] {
		const builtinNames = new Set(getBuiltinSlashCommands().map((command) => command.name));
		return extensionRunner
			.getRegisteredCommands()
			.filter((command) => builtinNames.has(command.name))
			.map((command) => ({
				type: "warning" as const,
				message:
					command.invocationName === command.name
						? `Extension command '/${command.name}' conflicts with built-in interactive command. Skipping in autocomplete.`
						: `Extension command '/${command.name}' conflicts with built-in interactive command. Available as '/${command.invocationName}'.`,
				path: command.sourceInfo.path,
			}));
	}

	private createBaseAutocompleteProvider(): AutocompleteProvider {
		// Define commands for autocomplete
		const slashCommands: SlashCommand[] = getBuiltinSlashCommands().map((command) => ({
			name: command.name,
			description: command.description,
			...(command.argumentHint && { argumentHint: command.argumentHint }),
		}));

		const modelCommand = slashCommands.find((command) => command.name === "model");
		if (modelCommand) {
			modelCommand.getArgumentCompletions = (prefix: string): AutocompleteItem[] | null => {
				const models =
					this.session.scopedModels.length > 0
						? this.session.scopedModels.map((s) => s.model)
						: this.session.modelRuntime.getAvailableSnapshot();

				if (models.length === 0) return null;

				// Create items with provider/id format
				const items = models.map((m) => ({
					id: m.id,
					provider: m.provider,
					name: m.name,
					label: `${m.provider}/${m.id}`,
				}));

				return createFuzzyAutocompleteItems(items, prefix, getModelSearchText, (item) => ({
					value: item.label,
					label: item.id,
					description: item.provider,
				}));
			};
		}

		const thinkingCommand = slashCommands.find((command) => command.name === "thinking");
		if (thinkingCommand) {
			thinkingCommand.getArgumentCompletions = (prefix: string): AutocompleteItem[] | null => {
				return createFuzzyAutocompleteItems(
					this.session.getAvailableThinkingLevels(),
					prefix,
					(level) => level,
					(level) => ({
						value: level,
						label: level,
					}),
				);
			};
		}

		const loginCommand = slashCommands.find((command) => command.name === "login");
		if (loginCommand) {
			loginCommand.getArgumentCompletions = (prefix: string): AutocompleteItem[] | null => {
				const providers = getLoginProviderCompletionOptions(this.getLoginProviderOptions());
				return createFuzzyAutocompleteItems(providers, prefix, getLoginProviderSearchText, (provider) => ({
					value: provider.id,
					label: provider.id,
					description: formatLoginProviderCompletionDescription(provider),
				}));
			};
		}

		// Convert prompt templates to SlashCommand format for autocomplete
		const templateCommands: SlashCommand[] = this.session.promptTemplates.map((cmd) => ({
			name: cmd.name,
			description: this.prefixAutocompleteDescription(cmd.description, cmd.sourceInfo),
			...(cmd.argumentHint && { argumentHint: cmd.argumentHint }),
		}));

		// Convert extension commands to SlashCommand format
		const builtinCommandNames = new Set(slashCommands.map((c) => c.name));
		const extensionCommands: SlashCommand[] = this.session.extensionRunner
			.getRegisteredCommands()
			.filter((cmd) => !builtinCommandNames.has(cmd.name))
			.map((cmd) => ({
				name: cmd.invocationName,
				description: this.prefixAutocompleteDescription(cmd.description, cmd.sourceInfo),
				getArgumentCompletions: cmd.getArgumentCompletions,
			}));

		// Build skill commands from session.skills (if enabled)
		this.skillCommands.clear();
		const skillCommandList: SlashCommand[] = [];
		if (this.settingsManager.getEnableSkillCommands()) {
			for (const skill of this.session.resourceLoader.getSkills().skills) {
				const commandName = `skill:${skill.name}`;
				this.skillCommands.set(commandName, skill.filePath);
				skillCommandList.push({
					name: commandName,
					description: this.prefixAutocompleteDescription(skill.description, skill.sourceInfo),
				});
			}
		}

		return new CombinedAutocompleteProvider(
			[...slashCommands, ...templateCommands, ...extensionCommands, ...skillCommandList],
			this.sessionManager.getCwd(),
			this.fdPath,
		);
	}

	private setupAutocompleteProvider(): void {
		let provider = this.createBaseAutocompleteProvider();
		const triggerCharacters: string[] = [];
		for (const wrapProvider of this.autocompleteProviderWrappers) {
			provider = wrapProvider(provider);
			triggerCharacters.push(...(provider.triggerCharacters ?? []));
		}
		if (triggerCharacters.length > 0) {
			provider.triggerCharacters = [...new Set(triggerCharacters)];
		}

		this.autocompleteProvider = provider;
		this.defaultEditor.setAutocompleteProvider(provider);
		if (this.editor !== this.defaultEditor) {
			this.editor.setAutocompleteProvider?.(provider);
		}
	}

	private showStartupNoticesIfNeeded(): void {
		if (this.startupNoticesShown) {
			return;
		}
		this.startupNoticesShown = true;

		if (!this.changelogMarkdown) {
			return;
		}

		if (this.chatContainer.children.length > 0) {
			this.chatContainer.addChild(new Spacer(1));
		}
		this.chatContainer.addChild(new DynamicBorder());
		if (this.settingsManager.getCollapseChangelog()) {
			const versionMatch = this.changelogMarkdown.match(/##\s+\[?(\d+\.\d+\.\d+)\]?/);
			const latestVersion = versionMatch ? versionMatch[1] : this.version;
			const condensedText = t("startup.changelog.condensed", {
				version: latestVersion,
				command: theme.bold("/changelog"),
			});
			this.chatContainer.addChild(new Text(condensedText, 1, 0));
		} else {
			this.chatContainer.addChild(new ThemedText(() => theme.bold(theme.fg("accent", t("changelog.title"))), 1, 0));
			this.chatContainer.addChild(new Spacer(1));
			this.chatContainer.addChild(
				new Markdown(this.changelogMarkdown.trim(), 1, 0, this.getMarkdownThemeWithSettings()),
			);
			this.chatContainer.addChild(new Spacer(1));
		}
		this.chatContainer.addChild(new DynamicBorder());
	}

	private mountInteractiveTui(tui: TuiMainScreen | TuiAltScreen, components: readonly Component[]): void {
		for (const component of components) tui.addChild(component);
		if (TuiLayouts.isViewportTUI(tui)) {
			if (!this.fullscreenLayoutRoot) throw new Error("Fullscreen layout is not initialized");
			tui.setLayoutRoot(this.fullscreenLayoutRoot);
		}
	}

	private stopInteractiveTui(): void {
		this.chatSearchOverlay = undefined;
		this.chatSearch?.close();
		this.ui.stop({ preserveScreen: this.renderer.mode === "fullscreen" });
	}

	private switchTuiMode(mode: TuiMode, restoreProgress = true, startRenderer = true): boolean {
		const previousUi = this.renderer;
		if (mode === previousUi.mode) return true;
		if (previousUi.hasOverlayEntries) return false;

		const components = [...previousUi.children];
		const focus = previousUi.getFocusedComponent();
		const terminal = previousUi.terminal;
		const showHardwareCursor = previousUi.getShowHardwareCursor();
		const clearOnShrink = previousUi.getClearOnShrink();
		const onDebug = previousUi.onDebug;
		if (previousUi instanceof TuiMainScreen) {
			this.mainScreenRenderState = previousUi.captureRenderState();
		}

		previousUi.stop({ preserveScreen: true });
		previousUi.setFocus(null);
		previousUi.clear();
		if (TuiLayouts.isViewportTUI(previousUi)) previousUi.setLayoutRoot(undefined);

		const nextUi = createInteractiveTui({
			tuiMode: mode,
			showHardwareCursor,
			logDirectory: getAgentDir(),
			terminal,
			onRightClickPaste: this.onRightClickPaste,
			fullscreenCopyOnSelect: this.settingsManager.getFullscreenCopyOnSelect(),
			fullscreenWheelScrollLines: this.settingsManager.getFullscreenWheelScrollLines(),
		});
		nextUi.setClearOnShrink(clearOnShrink);
		nextUi.onDebug = onDebug;
		if (nextUi instanceof TuiMainScreen && this.mainScreenRenderState) {
			nextUi.restoreRenderState(this.mainScreenRenderState);
		}
		this.renderer = nextUi;
		this.defaultEditor?.setBordered(mode === "regular");
		this.options.tuiMode = mode;
		this.mountInteractiveTui(nextUi, components);
		nextUi.invalidate();
		nextUi.setFocus(focus);
		if (!startRenderer) return true;
		nextUi.start();
		this.themeController.rebindTui();
		this.rebindExtensionTerminalInputListeners();
		this.rebindFocusInputListener();
		this.rebindResizeListener();
		if (
			restoreProgress &&
			this.settingsManager.getShowTerminalProgress() &&
			(this.session.isStreaming || this.session.isCompacting)
		) {
			terminal.setProgress(true);
		}
		return true;
	}

	async init(): Promise<void> {
		if (this.isInitialized) return;

		this.registerSignalHandlers();

		// Load changelog (only show new entries, skip for resumed sessions)
		this.changelogMarkdown = this.getChangelogForDisplay();

		if (this.session.scopedModels.length > 0 && this.shouldShowStartupDetails()) {
			const modelList = this.session.scopedModels
				.map((sm) => {
					const thinkingStr = sm.thinkingLevel ? `:${sm.thinkingLevel}` : "";
					return `${sm.model.id}${thinkingStr}`;
				})
				.join(", ");
			const cycleKeys = this.keybindings.getKeys("app.model.cycleForward");
			const cycleHint =
				cycleKeys.length > 0
					? theme.fg("muted", ` (${formatKeyText(cycleKeys.join("/"), { capitalize: true })} to cycle)`)
					: "";
			console.log(theme.fg("dim", t("status.modelScope", { models: modelList, hint: cycleHint })));
		}

		// Keep one component tree and remount it when changing renderers.
		this.renderWidgets(); // Initialize with default spacer
		const prompt = new PromptInput(
			this.editorContainer,
			() => (this.editorContainer.children[0] === this.editor ? this.editor.getText() : undefined),
			() => (isUnknownModel(this.session.model) ? undefined : this.session.model?.id),
		);
		this.welcomeScreen = new WelcomeScreen(prompt, () => this.ui.terminal.rows, this.version);
		this.orchestratorPanel = new OrchestratorPanelComponent();
		this.orchestratorPanel.setDataProvider(() => this.collectOrchestratorAgents());
		this.orchestratorPanel.setMetricsProvider(() => this.currentSessionMetrics());
		this.orchestratorPanel.setTaskProvider(
			() => this.orchestratorTaskRows(),
			() => this.runtimeHost.orchestrator?.pendingDecisions?.() ?? 0,
		);
		this.orchestratorPanel.setStatusProvider(() => this.syncOrchestrationStatus());
		// The sidebar body has no hint row; the contextual keys show once when the panel takes focus.
		this.orchestratorPanel.onFocusHint = (hint) => this.showStatus(hint);
		this.orchestratorPanel.onUpdate = () => this.ui.requestRender();
		this.orchestratorPanel.onClose = () => {
			this.sidebarEnabled = false;
			this.syncSidebarFocus();
			this.ui.requestRender();
		};
		this.orchestratorPanel.onCancelTurn = () => this.cancelRunningTurn();
		// The panel's clipboard services come from the renderer, like every other pane's.
		this.orchestratorPanel.onCopy = () =>
			void this.handleCopyCommand({ flashConfirmation: true, preferSelection: true });
		// Panel navigation always proceeds: a question dialog parks while a view is open and is
		// reinstalled, focused, when the user returns to the root chat.
		this.orchestratorPanel.onOpenAgent = (taskId) => this.openAgentView(taskId);
		this.orchestratorPanel.onOpenMain = () => this.openMainSession();
		this.orchestratorPanel.onDeleteSelection = (target) => void this.deleteOrchestrationNode(target);
		this.orchestratorPanel.onOpenPending = () => this.openPendingView();
		this.orchestratorPanel.onCancelAgent = (taskId) => this.cancelOrchestratorAgent(taskId);
		this.orchestratorPanel.onWorktreeError = (message) => this.showError(message);
		this.orchestratorPanel.onWorktreeBlocked = (message) => this.showStatus(message);
		this.orchestratorPanel.onCreateWorktree = () => void this.createWorktreeFromPanel();
		this.orchestratorPanel.onIntegrateWorktree = (sourceId) => void this.integrateWorktreeFromPanel(sourceId);
		this.orchestratorPanel.onRemoveWorktree = (worktreeId) => void this.removeWorktreeFromPanel(worktreeId);
		this.bindOrchestratorPanel();
		this.orchestratorPanel.refresh();
		const viewport = createChatViewport({
			document: this.transcriptHost,
			emptyState: this.welcomeScreen,
			isEmpty: () => !this.conversationStarted && !this.agentView && !this.pendingView,
			pendingMessages: this.pendingMessagesContainer,
			status: this.statusContainer,
			widgetsAbove: this.widgetContainerAbove,
			editor: prompt,
			widgetsBelow: this.widgetContainerBelow,
			inputVisible: () => this.isInputFrameVisible(),
			footer: {
				render: (width) => (this.customFooter ? this.footerContainer.render(width) : []),
				invalidate: () => this.footerContainer.invalidate(),
				handleMouse: (event) => this.footerContainer.handleMouse(event),
			},
			borderStyle: (text) => theme.fg("border", text),
			focusedBorderStyle: (text) => theme.fg("accent", text),
			sidebar: this.orchestratorPanel,
			sidebarTitle: t("orchestrator.panel.sidebarTitle"),
			sidebarScrollable: false,
			sidebarVisible: () => this.isSidebarVisible(),
			scrollbar: this.settingsManager.getFullscreenScrollbar(),
			scrollbarTrackStyle: (text) => theme.fg("scrollbarTrack", text),
			scrollbarThumbStyle: (text) => theme.fg("scrollbarThumb", text),
			searchStyles: {
				match: (text) => theme.underline(theme.bg("searchMatchBg", theme.fg("searchMatchText", text))),
				currentMatch: (text) =>
					theme.bold(theme.inverse(theme.bg("searchMatchBg", theme.fg("searchMatchText", text)))),
				navigationButton: (text, hovered) => (hovered ? theme.underline(text) : text),
			},
			searchLabels: {
				placeholder: t("tui.findInTranscript"),
				noMatches: t("tui.noMatches"),
				unboundKey: t("tui.unboundKey"),
			},
			onSearchClose: () => this.closeTranscriptSearch(),
			requestRender: () => this.ui.requestRender(),
			// While the pending view is open the main editor stays in the slot as the interjection
			// surface, so a click inside the input frame focuses the editor in both cases.
			onFocusEditor: () => this.ui.setFocus(this.editor),
			// With the pending view open the main editor is the interjection surface and always sits
			// in the slot, even while a dialog parks. Otherwise an installed dialog owns the slot.
			canFocusEditor: () => this.canFocusEditor(),
			onEditorInput: (data) => this.editor.handleInput(data),
			onEditorFocusChange: (focused) => {
				if (TuiLayouts.isFocusable(this.editor)) this.editor.focused = focused;
			},
			isEditorFocused: () =>
				this.ui.getFocusedComponent() === this.editor ||
				(TuiLayouts.isFocusable(this.editor) && this.editor.focused),
			onClearEditorSelection: () => this.editor.clearTextSelection?.(),
			onCancelTurn: () => this.cancelRunningTurn(),
			onCopy: () => void this.handleCopyCommand({ flashConfirmation: true, preferSelection: true }),
			// The read-only child transcript or the pending-decision view owns the pane's keys and click
			// focus while it is open.
			keyboardOwner: () => this.agentView?.view ?? this.pendingView,
		});
		this.transcriptScrollView = viewport.transcript;
		this.inputPane = viewport.inputPane;
		this.chatSearch = viewport.search;
		this.fullscreenLayoutRoot = viewport.root;
		this.mountInteractiveTui(this.renderer, [
			this.documentContainer,
			this.pendingMessagesContainer,
			this.statusContainer,
			this.widgetContainerAbove,
			this.editorContainer,
			this.widgetContainerBelow,
			this.footerContainer,
		]);
		// Accept text while startup completes, but only enable interrupt, exit, and submission feedback.
		this.defaultEditor.onAction("app.clear", () => this.handleCtrlC());
		this.defaultEditor.onCtrlD = () => this.handleCtrlD();
		this.defaultEditor.onSubmit = (text) => this.handleStartupSubmit(text);
		this.ui.setFocus(this.editor);

		// Start the UI before initializing extensions so session_start handlers can use interactive dialogs
		this.ui.start();
		this.rebindFocusInputListener();
		this.rebindResizeListener();
		this.isInitialized = true;
		this.programStatus.report();
		this.ensurePngTranscoder();

		this.themeController.applyFromSettings();
		// The header and startup notices bake theme colors into their text, so build them once the terminal
		// reported its colors. This ends at the terminal's DA1 reply, or after 100 ms if it answers nothing.
		await this.themeController.waitForTerminalColors();

		// Add header with keybindings from config (unless silenced)
		if (this.shouldShowStartupHeader()) {
			const showDetails = this.shouldShowStartupDetails();
			// The mark draws the leading V, so the wordmark starts at "anora" immediately after its lowest line. Narrow
			// terminals drop the hints first and then the mark itself, so the header never wraps.
			const withLogo = (hints: string) => {
				const { columns, rows } = this.ui.terminal;
				const title = `${vanoraWordmarkTail()} ${theme.fg("dim", `v${this.version}`)}`;
				if (columns < 20) return `${vanoraWordmark()} ${theme.fg("dim", `v${this.version}`)}`;
				const [top, middle, bottom] = vanoraMarkLines();
				const header = `${top}\n${middle}\n${bottom} ${title}`;
				return columns < 30 || rows < 14 ? header : `${header}\n${hints}`;
			};

			// Build startup instructions using keybinding hint helpers
			const hint = (keybinding: AppKeybinding, description: string) => keyHint(keybinding, description);

			const expandedInstructions = () =>
				[
					hint("app.interrupt", t("startup.hint.interrupt")),
					hint("app.clear", t("startup.hint.clear")),
					rawKeyHint(`${keyText("app.clear")} ${t("startup.hint.twice")}`, t("startup.hint.exitTwice")),
					hint("app.exit", t("startup.hint.exitEmpty")),
					hint("app.suspend", t("startup.hint.suspend")),
					keyHint("tui.editor.deleteToLineEnd", t("startup.hint.deleteToEnd")),
					hint("app.thinking.cycle", t("startup.hint.cycleThinking")),
					rawKeyHint(
						`${keyText("app.model.cycleForward")}/${keyText("app.model.cycleBackward")}`,
						t("startup.hint.cycleModels"),
					),
					hint("app.model.select", t("startup.hint.selectModel")),
					hint("app.tools.expand", t("startup.hint.expandTools")),
					hint("app.thinking.toggle", t("startup.hint.expandThinking")),
					hint("app.editor.external", t("startup.hint.externalEditor")),
					rawKeyHint("/", t("startup.hint.commands")),
					rawKeyHint("!", t("startup.hint.runBash")),
					rawKeyHint("!!", t("startup.hint.runBashNoContext")),
					hint("app.message.followUp", t("startup.hint.queueFollowUp")),
					hint("app.message.dequeue", t("startup.hint.editQueued")),
					hint("app.clipboard.pasteImage", t("startup.hint.pasteClipboard")),
					rawKeyHint("drop files", t("startup.hint.attachFiles")),
				].join("\n");
			const compactInstructions = () =>
				[
					hint("app.interrupt", t("startup.hint.compactInterrupt")),
					rawKeyHint(`${keyText("app.clear")}/${keyText("app.exit")}`, t("startup.hint.clearExit")),
					rawKeyHint("/", t("startup.hint.compactCommands")),
					rawKeyHint("!", t("startup.hint.bash")),
					hint("app.tools.expand", t("startup.hint.more")),
				].join(theme.fg("muted", " · "));
			const compactOnboarding = () =>
				theme.fg(
					"dim",
					t(showDetails ? "startup.compactOnboardingDetails" : "startup.compactOnboarding", {
						key: keyText("app.tools.expand"),
					}),
				);
			const onboarding = () => theme.fg("dim", t("startup.onboarding"));
			const header = new BuiltInHeader(
				() => `${withLogo(compactInstructions())}\n${compactOnboarding()}\n\n${onboarding()}`,
				() => `${withLogo(expandedInstructions())}\n\n${onboarding()}`,
				this.getStartupExpansionState(),
				1,
				0,
			);
			header.onLogoClick = (column, row) => {
				playVanoraLogo3d(this.renderer, column, row);
			};
			this.builtInHeader = header;

			// Setup UI layout
			this.headerContainer.addChild(new Spacer(1));
			this.headerContainer.addChild(this.builtInHeader);
			this.headerContainer.addChild(new Spacer(1));
		} else {
			// Minimal header when silenced
			this.builtInHeader = new Text("", 0, 0);
			this.headerContainer.addChild(this.builtInHeader);
		}
		this.ui.requestRender();

		// Ensure fd and rg are available after mounting the TUI (downloads if missing, adds to PATH via getBinDir)
		// so slow downloads do not make startup appear frozen.
		// Both are needed: fd for autocomplete, rg for grep tool and bash commands.
		const [fdPath] = await Promise.all([
			ensureTool("fd", (status) => this.showManagedToolStatus(status)),
			ensureTool("rg", (status) => this.showManagedToolStatus(status)),
		]);
		this.fdPath = fdPath;

		// Enable the remaining input handlers only after managed-tool setup completes.
		this.setupKeyHandlers();
		this.setupEditorSubmitHandler();
		this.ui.requestRender();

		// Initialize extensions first so resources are shown before messages
		await this.rebindCurrentSession();

		// Render initial messages AFTER showing loaded resources
		this.renderInitialMessages();

		// Set up theme file watcher
		onThemeChange(() => {
			this.ui.invalidate();
			this.updateEditorBorderColor();
			this.ui.requestRender();
		});

		// Set up git branch watcher (uses provider instead of footer)
		this.footerDataProvider.onBranchChange(() => {
			this.ui.requestRender();
		});

		// Initialize available provider count for footer display
		await this.updateAvailableProviderCount();

		// Flush the completed startup state before loading the remaining syntax grammars.
		this.ui.renderNow();
		void loadAllHighlightLanguages().then(() => {
			if (!this.isInitialized) return;
			this.ui.invalidate();
			this.ui.requestRender();
		});
	}

	/**
	 * Update terminal title with session name and cwd.
	 */
	private updateTerminalTitle(): void {
		const cwdBasename = path.basename(this.sessionManager.getCwd());
		const sessionName = this.sessionManager.getSessionName();
		if (sessionName) {
			this.ui.terminal.setTitle(`${APP_TITLE} - ${sessionName} - ${cwdBasename}`);
		} else {
			this.ui.terminal.setTitle(`${APP_TITLE} - ${cwdBasename}`);
		}
	}

	/**
	 * Run the interactive mode. This is the main entry point.
	 * Initializes the UI, shows warnings, processes initial messages, and starts the interactive loop.
	 */
	async run(): Promise<void> {
		await this.init();

		if (!process.env.VANORA_OFFLINE) {
			const controller = new AbortController();
			const timeout = setTimeout(() => controller.abort(), 15_000);
			void refreshModelCatalogs(this.session.modelRuntime, controller.signal)
				.then(() => this.updateAvailableProviderCount())
				.catch(() => {})
				.finally(() => clearTimeout(timeout));
		}

		// Start version check asynchronously
		checkForNewVanoraVersion(this.version).then((newRelease) => {
			if (newRelease) {
				this.showNewVersionNotification(newRelease);
			}
		});

		// Start package update check asynchronously
		this.checkForPackageUpdates()
			.then((updates) => {
				if (updates.length > 0) {
					this.showPackageUpdateNotification(updates);
				}
			})
			.finally(() => {
				// On Windows, npm can overwrite the shared console title while checking
				// extension package versions. Restore Pi's title after the startup check.
				if (process.platform === "win32" && this.isInitialized) {
					this.updateTerminalTitle();
				}
			});

		// Check tmux keyboard setup asynchronously
		this.checkTmuxKeyboardSetup().then((warning) => {
			if (warning) {
				this.showWarning(warning);
			}
		});

		// Show startup warnings
		const {
			migratedProviders,
			startupDiagnostics,
			modelFallbackMessage,
			initialMessage,
			initialImages,
			initialMessages,
		} = this.options;

		for (const diagnostic of startupDiagnostics ?? []) {
			if (diagnostic.type === "error") {
				this.showError(diagnostic.message);
			} else if (diagnostic.type === "warning") {
				this.showWarning(diagnostic.message);
			} else {
				this.showStatus(diagnostic.message);
			}
		}

		if (migratedProviders && migratedProviders.length > 0) {
			this.showWarning(t("warning.migratedCredentials", { providers: migratedProviders.join(", ") }));
		}

		const modelsJsonError = this.session.modelRuntime.getError();
		if (modelsJsonError) {
			this.showError(t("error.modelsJson", { error: modelsJsonError }));
		}

		if (modelFallbackMessage) {
			this.showWarning(modelFallbackMessage);
		}

		const crash = takeUnnotifiedCrash();
		if (crash) {
			const when = new Date(crash.timestamp).toLocaleString();
			this.showWarning(t("warning.crash", { app: APP_NAME, when, message: crash.message }));
		}

		void this.maybeWarnAboutAnthropicSubscriptionAuth();

		this.updateGoalStatus?.();

		// Process initial messages
		if (initialMessage) {
			this.startConversation(initialMessage);
			try {
				await this.session.prompt(initialMessage, { images: initialImages });
			} catch (error: unknown) {
				const errorMessage = error instanceof Error ? error.message : t("error.unknownErrorOccurred");
				this.showError(errorMessage);
			}
		}

		if (initialMessages) {
			for (const message of initialMessages) {
				this.startConversation(message);
				try {
					await this.session.prompt(message);
				} catch (error: unknown) {
					const errorMessage = error instanceof Error ? error.message : t("error.unknownErrorOccurred");
					this.showError(errorMessage);
				}
			}
		}

		// Main interactive loop
		while (true) {
			const userInput = await this.getUserInput();
			try {
				await this.session.prompt(userInput);
			} catch (error: unknown) {
				const errorMessage = error instanceof Error ? error.message : t("error.unknownErrorOccurred");
				this.showError(errorMessage);
			}
		}
	}

	private async checkForPackageUpdates(): Promise<string[]> {
		if (process.env.VANORA_OFFLINE) {
			return [];
		}

		try {
			const packageManager = new DefaultPackageManager({
				cwd: this.sessionManager.getCwd(),
				agentDir: getAgentDir(),
				settingsManager: this.settingsManager,
			});
			const updates = await packageManager.checkForAvailableUpdates();
			return updates.map((update) => update.displayName);
		} catch {
			return [];
		}
	}

	private async checkTmuxKeyboardSetup(): Promise<string | undefined> {
		if (!process.env.TMUX) return undefined;

		const runTmuxShow = (option: string): Promise<string | undefined> => {
			return new Promise((resolve) => {
				const proc = spawn("tmux", ["show", "-gv", option], {
					stdio: ["ignore", "pipe", "ignore"],
				});
				let stdout = "";
				const timer = setTimeout(() => {
					proc.kill();
					resolve(undefined);
				}, 2000);

				proc.stdout?.on("data", (data) => {
					stdout += data.toString();
				});
				proc.on("error", () => {
					clearTimeout(timer);
					resolve(undefined);
				});
				proc.on("close", (code) => {
					clearTimeout(timer);
					resolve(code === 0 ? stdout.trim() : undefined);
				});
			});
		};

		const [extendedKeys, extendedKeysFormat] = await Promise.all([
			runTmuxShow("extended-keys"),
			runTmuxShow("extended-keys-format"),
		]);

		// If we couldn't query tmux (timeout, sandbox, etc.), don't warn
		if (extendedKeys === undefined) return undefined;

		if (extendedKeys !== "on" && extendedKeys !== "always") {
			return t("warning.tmuxExtendedKeys");
		}

		if (extendedKeysFormat === "xterm") {
			return t("warning.tmuxExtendedKeysFormat");
		}

		return undefined;
	}

	/**
	 * Get changelog entries to display on startup.
	 * Only shows new entries since last seen version, skips for resumed sessions.
	 */
	private getChangelogForDisplay(): string | undefined {
		// Skip changelog for resumed/continued sessions (already have messages)
		if (this.session.state.messages.length > 0) {
			return undefined;
		}

		const lastVersion = this.settingsManager.getLastChangelogVersion();
		const changelogPath = getChangelogPath();
		const entries = parseChangelog(changelogPath);

		if (!lastVersion) {
			// Fresh install - record the version, send telemetry, don't show changelog
			this.settingsManager.setLastChangelogVersion(VERSION);
			this.reportInstallTelemetry(VERSION);
			return undefined;
		}

		const newEntries = getNewEntries(entries, lastVersion);
		if (newEntries.length > 0) {
			this.settingsManager.setLastChangelogVersion(VERSION);
			this.reportInstallTelemetry(VERSION);
			return newEntries.map((e) => normalizeChangelogLinks(e.content, e)).join("\n\n");
		}

		return undefined;
	}

	private reportInstallTelemetry(version: string): void {
		if (process.env.VANORA_OFFLINE) {
			return;
		}

		if (!isInstallTelemetryEnabled(this.settingsManager)) {
			return;
		}

		void fetch(`https://pi.dev/api/report-install?version=${encodeURIComponent(version)}`, {
			headers: {
				"User-Agent": getVanoraUserAgent(version),
			},
			signal: AbortSignal.timeout(5000),
		})
			.then(() => undefined)
			.catch(() => undefined);
	}

	private getMarkdownThemeWithSettings(): MarkdownTheme {
		return {
			...getMarkdownTheme(),
			codeBlockIndent: this.settingsManager.getCodeBlockIndent(),
		};
	}

	// =========================================================================
	// Extension System
	// =========================================================================

	private formatDisplayPath(p: string): string {
		const home = os.homedir();
		let result = p;

		// Replace home directory with ~
		if (result.startsWith(home)) {
			result = `~${result.slice(home.length)}`;
		}

		return result;
	}

	private formatExtensionDisplayPath(path: string): string {
		let result = this.formatDisplayPath(path);
		result = result.replace(/\/index\.ts$/, "").replace(/\/index\.js$/, "");
		return result;
	}

	private formatContextPath(p: string): string {
		const cwd = path.resolve(this.sessionManager.getCwd());
		const absolutePath = path.isAbsolute(p) ? path.resolve(p) : path.resolve(cwd, p);
		const relativePath = getCwdRelativePath(absolutePath, cwd);
		if (relativePath !== undefined) {
			return relativePath;
		}

		return this.formatDisplayPath(absolutePath);
	}

	private getStartupExpansionState(): boolean {
		return this.options.verbose || this.toolOutputExpanded;
	}

	/** Startup header (logo, version, key hints). Hidden only by quietStartup: true. */
	private shouldShowStartupHeader(): boolean {
		return this.options.verbose === true || this.settingsManager.getQuietStartup() !== true;
	}

	/** Startup details (model scope, loaded resources). Hidden by quietStartup: true or "header". */
	private shouldShowStartupDetails(): boolean {
		return this.options.verbose === true || this.settingsManager.getQuietStartup() === false;
	}

	/**
	 * Get a short path relative to the package root for display.
	 */
	private getShortPath(fullPath: string, sourceInfo?: SourceInfo): string {
		const normalizedFullPath = fullPath.replace(/\\/g, "/");
		const baseDir = sourceInfo?.baseDir;
		if (baseDir && this.isPackageSource(sourceInfo)) {
			const normalizedBaseDir = baseDir.replace(/\\/g, "/");
			const npmRootMatch = normalizedBaseDir.match(/^(.*\/node_modules)\/(@?[^/]+(?:\/[^/]+)?)$/);
			// If fullPath is under the same node_modules root as baseDir, preserve that relative topology.
			if (npmRootMatch?.[1] && normalizedFullPath.startsWith(`${npmRootMatch[1]}/`)) {
				return path.posix.relative(normalizedBaseDir, normalizedFullPath);
			}

			const relativePath = path.relative(path.resolve(baseDir), path.resolve(fullPath));
			if (
				relativePath &&
				relativePath !== "." &&
				!relativePath.startsWith("..") &&
				!relativePath.startsWith(`..${path.sep}`) &&
				!path.isAbsolute(relativePath)
			) {
				return relativePath.replace(/\\/g, "/");
			}
		}

		const source = sourceInfo?.source ?? "";
		const npmMatch = normalizedFullPath.match(/node_modules\/(@?[^/]+(?:\/[^/]+)?)\/(.*)/);
		if (npmMatch && source.startsWith("npm:")) {
			return npmMatch[2];
		}

		const gitMatch = normalizedFullPath.match(/git\/[^/]+\/[^/]+\/(.*)/);
		if (gitMatch && source.startsWith("git:")) {
			return gitMatch[1];
		}

		return this.formatDisplayPath(fullPath);
	}

	private getCompactPathLabel(resourcePath: string, sourceInfo?: SourceInfo): string {
		const shortPath = this.getShortPath(resourcePath, sourceInfo);
		const normalizedPath = shortPath.replace(/\\/g, "/");
		const segments = normalizedPath.split("/").filter((segment) => segment.length > 0 && segment !== "~");
		if (segments.length > 0) {
			return segments[segments.length - 1]!;
		}
		return shortPath;
	}

	private getCompactPackageSourceLabel(sourceInfo?: SourceInfo): string {
		const source = sourceInfo?.source ?? "";
		if (source.startsWith("npm:")) {
			return source.slice("npm:".length) || source;
		}

		const gitSource = parseGitUrl(source);
		if (gitSource) {
			return gitSource.path || source;
		}

		return source;
	}

	private getCompactExtensionLabel(resourcePath: string, sourceInfo?: SourceInfo): string {
		if (!this.isPackageSource(sourceInfo)) {
			return this.getCompactPathLabel(resourcePath, sourceInfo);
		}

		const sourceLabel = this.getCompactPackageSourceLabel(sourceInfo);
		if (!sourceLabel) {
			return this.getCompactPathLabel(resourcePath, sourceInfo);
		}

		const shortPath = this.getShortPath(resourcePath, sourceInfo).replace(/\\/g, "/");
		const packagePath = shortPath.startsWith("extensions/") ? shortPath.slice("extensions/".length) : shortPath;
		const parsedPath = path.posix.parse(packagePath);

		if (parsedPath.name === "index") {
			return !parsedPath.dir || parsedPath.dir === "." ? sourceLabel : `${sourceLabel}:${parsedPath.dir}`;
		}

		return `${sourceLabel}:${packagePath}`;
	}

	private getCompactDisplayPathSegments(resourcePath: string): string[] {
		return this.formatDisplayPath(resourcePath)
			.replace(/\\/g, "/")
			.split("/")
			.filter((segment) => segment.length > 0 && segment !== "~");
	}

	private getCompactNonPackageExtensionLabel(
		resourcePath: string,
		index: number,
		allPaths: Array<{ path: string; segments: string[] }>,
	): string {
		const segments = allPaths[index]?.segments;
		if (!segments || segments.length === 0) {
			return this.getCompactPathLabel(resourcePath);
		}

		for (let segmentCount = 1; segmentCount <= segments.length; segmentCount += 1) {
			const candidate = segments.slice(-segmentCount).join("/");
			const isUnique = allPaths.every((item, itemIndex) => {
				if (itemIndex === index) {
					return true;
				}
				return item.segments.slice(-segmentCount).join("/") !== candidate;
			});

			if (isUnique) {
				return candidate;
			}
		}

		return segments.join("/");
	}

	private getCompactExtensionLabels(extensions: Array<{ path: string; sourceInfo?: SourceInfo }>): string[] {
		const nonPackageExtensions = extensions
			.map((extension) => {
				const segments = this.getCompactDisplayPathSegments(extension.path);
				const lastSegment = segments[segments.length - 1];
				if (segments.length > 1 && (lastSegment === "index.ts" || lastSegment === "index.js")) {
					segments.pop();
				}
				return {
					path: extension.path,
					sourceInfo: extension.sourceInfo,
					segments,
				};
			})
			.filter((extension) => !this.isPackageSource(extension.sourceInfo));

		return extensions.map((extension) => {
			if (this.isPackageSource(extension.sourceInfo)) {
				return this.getCompactExtensionLabel(extension.path, extension.sourceInfo);
			}

			const nonPackageIndex = nonPackageExtensions.findIndex((item) => item.path === extension.path);
			if (nonPackageIndex === -1) {
				return this.getCompactPathLabel(extension.path, extension.sourceInfo);
			}

			return this.getCompactNonPackageExtensionLabel(extension.path, nonPackageIndex, nonPackageExtensions);
		});
	}

	private getDisplaySourceInfo(sourceInfo?: SourceInfo): {
		label: string;
		scopeLabel?: string;
		color: "accent" | "muted";
	} {
		const source = sourceInfo?.source ?? "local";
		const scope = sourceInfo?.scope ?? "project";
		if (source === "local") {
			if (scope === "user") {
				return { label: "user", color: "muted" };
			}
			if (scope === "project") {
				return { label: "project", color: "muted" };
			}
			if (scope === "temporary") {
				return { label: "path", scopeLabel: "temp", color: "muted" };
			}
			return { label: "path", color: "muted" };
		}

		if (source === "cli") {
			return { label: "path", scopeLabel: scope === "temporary" ? "temp" : undefined, color: "muted" };
		}

		const scopeLabel =
			scope === "user" ? "user" : scope === "project" ? "project" : scope === "temporary" ? "temp" : undefined;
		return { label: source, scopeLabel, color: "accent" };
	}

	private getScopeGroup(sourceInfo?: SourceInfo): "user" | "project" | "path" {
		const source = sourceInfo?.source ?? "local";
		const scope = sourceInfo?.scope ?? "project";
		if (source === "cli" || scope === "temporary") return "path";
		if (scope === "user") return "user";
		if (scope === "project") return "project";
		return "path";
	}

	private isPackageSource(sourceInfo?: SourceInfo): boolean {
		const source = sourceInfo?.source ?? "";
		return source.startsWith("npm:") || source.startsWith("git:");
	}

	private buildScopeGroups(items: Array<{ path: string; sourceInfo?: SourceInfo }>): Array<{
		scope: "user" | "project" | "path";
		paths: Array<{ path: string; sourceInfo?: SourceInfo }>;
		packages: Map<string, Array<{ path: string; sourceInfo?: SourceInfo }>>;
	}> {
		const groups: Record<
			"user" | "project" | "path",
			{
				scope: "user" | "project" | "path";
				paths: Array<{ path: string; sourceInfo?: SourceInfo }>;
				packages: Map<string, Array<{ path: string; sourceInfo?: SourceInfo }>>;
			}
		> = {
			user: { scope: "user", paths: [], packages: new Map() },
			project: { scope: "project", paths: [], packages: new Map() },
			path: { scope: "path", paths: [], packages: new Map() },
		};

		for (const item of items) {
			const groupKey = this.getScopeGroup(item.sourceInfo);
			const group = groups[groupKey];
			const source = item.sourceInfo?.source ?? "local";

			if (this.isPackageSource(item.sourceInfo)) {
				const list = group.packages.get(source) ?? [];
				list.push(item);
				group.packages.set(source, list);
			} else {
				group.paths.push(item);
			}
		}

		return [groups.project, groups.user, groups.path].filter(
			(group) => group.paths.length > 0 || group.packages.size > 0,
		);
	}

	private formatScopeGroups(
		groups: Array<{
			scope: "user" | "project" | "path";
			paths: Array<{ path: string; sourceInfo?: SourceInfo }>;
			packages: Map<string, Array<{ path: string; sourceInfo?: SourceInfo }>>;
		}>,
		options: {
			formatPath: (item: { path: string; sourceInfo?: SourceInfo }) => string;
			formatPackagePath: (item: { path: string; sourceInfo?: SourceInfo }, source: string) => string;
		},
	): string {
		const lines: string[] = [];

		for (const group of groups) {
			lines.push(`  ${theme.fg("accent", group.scope)}`);

			const sortedPaths = [...group.paths].sort((a, b) => a.path.localeCompare(b.path));
			for (const item of sortedPaths) {
				lines.push(theme.fg("dim", `    ${options.formatPath(item)}`));
			}

			const sortedPackages = Array.from(group.packages.entries()).sort(([a], [b]) => a.localeCompare(b));
			for (const [source, items] of sortedPackages) {
				lines.push(`    ${theme.fg("mdLink", source)}`);
				const sortedPackagePaths = [...items].sort((a, b) => a.path.localeCompare(b.path));
				for (const item of sortedPackagePaths) {
					lines.push(theme.fg("dim", `      ${options.formatPackagePath(item, source)}`));
				}
			}
		}

		return lines.join("\n");
	}

	private findSourceInfoForPath(p: string, sourceInfos: Map<string, SourceInfo>): SourceInfo | undefined {
		const exact = sourceInfos.get(p);
		if (exact) return exact;

		let current = p;
		while (current.includes("/")) {
			current = current.substring(0, current.lastIndexOf("/"));
			const parent = sourceInfos.get(current);
			if (parent) return parent;
		}

		return undefined;
	}

	private formatPathWithSource(p: string, sourceInfo?: SourceInfo): string {
		if (sourceInfo) {
			const shortPath = this.getShortPath(p, sourceInfo);
			const { label, scopeLabel } = this.getDisplaySourceInfo(sourceInfo);
			const labelText = scopeLabel ? `${label} (${scopeLabel})` : label;
			return `${labelText} ${shortPath}`;
		}
		return this.formatDisplayPath(p);
	}

	private formatDiagnostics(diagnostics: readonly ResourceDiagnostic[], sourceInfos: Map<string, SourceInfo>): string {
		const lines: string[] = [];

		// Group collision diagnostics by name
		const collisions = new Map<string, ResourceDiagnostic[]>();
		const otherDiagnostics: ResourceDiagnostic[] = [];

		for (const d of diagnostics) {
			if (d.type === "collision" && d.collision) {
				const list = collisions.get(d.collision.name) ?? [];
				list.push(d);
				collisions.set(d.collision.name, list);
			} else {
				otherDiagnostics.push(d);
			}
		}

		// Format collision diagnostics grouped by name
		for (const [name, collisionList] of collisions) {
			const first = collisionList[0]?.collision;
			if (!first) continue;
			lines.push(theme.fg("warning", `  "${name}" collision:`));
			lines.push(
				theme.fg(
					"dim",
					`    ${theme.fg("success", "✓")} ${this.formatPathWithSource(first.winnerPath, this.findSourceInfoForPath(first.winnerPath, sourceInfos))}`,
				),
			);
			for (const d of collisionList) {
				if (d.collision) {
					lines.push(
						theme.fg(
							"dim",
							`    ${theme.fg("warning", "✗")} ${this.formatPathWithSource(d.collision.loserPath, this.findSourceInfoForPath(d.collision.loserPath, sourceInfos))} (skipped)`,
						),
					);
				}
			}
		}

		for (const d of otherDiagnostics) {
			if (d.path) {
				const formattedPath = this.formatPathWithSource(d.path, this.findSourceInfoForPath(d.path, sourceInfos));
				lines.push(theme.fg(d.type === "error" ? "error" : "warning", `  ${formattedPath}`));
				lines.push(theme.fg(d.type === "error" ? "error" : "warning", `    ${d.message}`));
			} else {
				lines.push(theme.fg(d.type === "error" ? "error" : "warning", `  ${d.message}`));
			}
		}

		return lines.join("\n");
	}

	private showLoadedResources(options?: {
		extensions?: Array<{ path: string; sourceInfo?: SourceInfo }>;
		force?: boolean;
		showDiagnosticsWhenQuiet?: boolean;
	}): void {
		// Resource rendering is idempotent; chat clears no longer clear this separate container.
		this.loadedResourcesContainer.clear();

		const showListing = options?.force || this.shouldShowStartupDetails();
		const showDiagnostics = showListing || options?.showDiagnosticsWhenQuiet === true;
		if (!showListing && !showDiagnostics) {
			return;
		}

		const sectionHeader = (name: string, color: ThemeColor = "mdHeading") => theme.fg(color, `[${name}]`);
		const formatCompactList = (items: string[], options?: { sort?: boolean }): string => {
			const labels = items.map((item) => item.trim()).filter((item) => item.length > 0);
			if (options?.sort !== false) {
				labels.sort((a, b) => a.localeCompare(b));
			}
			return theme.fg("dim", `  ${labels.join(", ")}`);
		};
		// Bodies are built on demand so the listing follows theme changes.
		const addLoadedSection = (
			name: string,
			collapsedBody: () => string,
			expandedBody = collapsedBody,
			color: ThemeColor = "mdHeading",
		): void => {
			const section = new ExpandableText(
				() => `${sectionHeader(name, color)}\n${collapsedBody()}`,
				() => `${sectionHeader(name, color)}\n${expandedBody()}`,
				this.getStartupExpansionState(),
				0,
				0,
			);
			this.loadedResourcesContainer.addChild(section);
			this.loadedResourcesContainer.addChild(new Spacer(1));
		};

		const skillsResult = this.session.resourceLoader.getSkills();
		const promptsResult = this.session.resourceLoader.getPrompts();
		const themesResult = this.session.resourceLoader.getThemes();
		const extensions =
			options?.extensions ??
			this.session.resourceLoader
				.getExtensions()
				.extensions.filter((extension) => !extension.hidden)
				.map((extension) => ({
					path: extension.path,
					sourceInfo: extension.sourceInfo,
				}));
		const sourceInfos = new Map<string, SourceInfo>();
		for (const extension of extensions) {
			if (extension.sourceInfo) {
				sourceInfos.set(extension.path, extension.sourceInfo);
			}
		}
		for (const skill of skillsResult.skills) {
			if (skill.sourceInfo) {
				sourceInfos.set(skill.filePath, skill.sourceInfo);
			}
		}
		for (const prompt of promptsResult.prompts) {
			if (prompt.sourceInfo) {
				sourceInfos.set(prompt.filePath, prompt.sourceInfo);
			}
		}
		for (const loadedTheme of themesResult.themes) {
			if (loadedTheme.sourcePath && loadedTheme.sourceInfo) {
				sourceInfos.set(loadedTheme.sourcePath, loadedTheme.sourceInfo);
			}
		}

		if (showListing) {
			const systemPromptSource = this.session.resourceLoader.getSystemPromptSource();
			const contextFiles = [
				...(systemPromptSource ? [systemPromptSource] : []),
				...this.session.resourceLoader.getAppendSystemPromptSources(),
				...this.session.resourceLoader.getAgentsFiles().agentsFiles,
			];
			if (contextFiles.length > 0) {
				this.loadedResourcesContainer.addChild(new Spacer(1));
				const contextList = () =>
					contextFiles.map((f) => theme.fg("dim", `  ${this.formatDisplayPath(f.path)}`)).join("\n");
				const contextCompactList = () =>
					formatCompactList(
						contextFiles.map((contextFile) => this.formatContextPath(contextFile.path)),
						{ sort: false },
					);
				addLoadedSection(t("startup.section.context"), contextCompactList, contextList);
			}

			const skills = skillsResult.skills;
			if (skills.length > 0) {
				const groups = this.buildScopeGroups(
					skills.map((skill) => ({ path: skill.filePath, sourceInfo: skill.sourceInfo })),
				);
				const skillList = () =>
					this.formatScopeGroups(groups, {
						formatPath: (item) => this.formatDisplayPath(item.path),
						formatPackagePath: (item) => this.getShortPath(item.path, item.sourceInfo),
					});
				const skillCompactList = () => formatCompactList(skills.map((skill) => skill.name));
				addLoadedSection(t("startup.section.skills"), skillCompactList, skillList);
			}

			const templates = this.session.promptTemplates;
			if (templates.length > 0) {
				const groups = this.buildScopeGroups(
					templates.map((template) => ({ path: template.filePath, sourceInfo: template.sourceInfo })),
				);
				const templateByPath = new Map(templates.map((t) => [t.filePath, t]));
				const templateList = () =>
					this.formatScopeGroups(groups, {
						formatPath: (item) => {
							const template = templateByPath.get(item.path);
							return template ? `/${template.name}` : this.formatDisplayPath(item.path);
						},
						formatPackagePath: (item) => {
							const template = templateByPath.get(item.path);
							return template ? `/${template.name}` : this.formatDisplayPath(item.path);
						},
					});
				const promptCompactList = () => formatCompactList(templates.map((template) => `/${template.name}`));
				addLoadedSection(t("startup.section.prompts"), promptCompactList, templateList);
			}

			if (extensions.length > 0) {
				const groups = this.buildScopeGroups(extensions);
				const extList = () =>
					this.formatScopeGroups(groups, {
						formatPath: (item) => this.formatExtensionDisplayPath(item.path),
						formatPackagePath: (item) =>
							this.formatExtensionDisplayPath(this.getShortPath(item.path, item.sourceInfo)),
					});
				const extensionLabels = this.getCompactExtensionLabels(extensions);
				const extensionCompactList = () => formatCompactList(extensionLabels);
				addLoadedSection(t("startup.section.extensions"), extensionCompactList, extList, "mdHeading");
			}
		}

		if (showDiagnostics) {
			const skillDiagnostics = skillsResult.diagnostics;
			if (skillDiagnostics.length > 0) {
				const warningLines = () => this.formatDiagnostics(skillDiagnostics, sourceInfos);
				this.loadedResourcesContainer.addChild(
					new ThemedText(
						() => `${theme.fg("warning", `[${t("startup.diagnostics.skillConflicts")}]`)}\n${warningLines()}`,
						0,
						0,
					),
				);
				this.loadedResourcesContainer.addChild(new Spacer(1));
			}

			const promptDiagnostics = promptsResult.diagnostics;
			if (promptDiagnostics.length > 0) {
				const warningLines = () => this.formatDiagnostics(promptDiagnostics, sourceInfos);
				this.loadedResourcesContainer.addChild(
					new ThemedText(
						() => `${theme.fg("warning", `[${t("startup.diagnostics.promptConflicts")}]`)}\n${warningLines()}`,
						0,
						0,
					),
				);
				this.loadedResourcesContainer.addChild(new Spacer(1));
			}

			const extensionDiagnostics: ResourceDiagnostic[] = [];
			const extensionsResult = this.session.resourceLoader.getExtensions();
			for (const error of extensionsResult.errors) {
				extensionDiagnostics.push({ type: "error", message: error.error, path: error.path });
			}
			for (const warning of extensionsResult.warnings ?? []) {
				extensionDiagnostics.push({ type: "warning", message: warning.warning, path: warning.path });
			}

			const commandDiagnostics = this.session.extensionRunner.getCommandDiagnostics();
			extensionDiagnostics.push(...commandDiagnostics);
			extensionDiagnostics.push(...this.getBuiltInCommandConflictDiagnostics(this.session.extensionRunner));

			const shortcutDiagnostics = this.session.extensionRunner.getShortcutDiagnostics();
			extensionDiagnostics.push(...shortcutDiagnostics);

			if (extensionDiagnostics.length > 0) {
				const warningLines = () => this.formatDiagnostics(extensionDiagnostics, sourceInfos);
				this.loadedResourcesContainer.addChild(
					new ThemedText(
						() => `${theme.fg("warning", `[${t("startup.diagnostics.extensionIssues")}]`)}\n${warningLines()}`,
						0,
						0,
					),
				);
				this.loadedResourcesContainer.addChild(new Spacer(1));
			}

			const themeDiagnostics = themesResult.diagnostics;
			if (themeDiagnostics.length > 0) {
				const warningLines = () => this.formatDiagnostics(themeDiagnostics, sourceInfos);
				this.loadedResourcesContainer.addChild(
					new ThemedText(
						() => `${theme.fg("warning", `[${t("startup.diagnostics.themeConflicts")}]`)}\n${warningLines()}`,
						0,
						0,
					),
				);
				this.loadedResourcesContainer.addChild(new Spacer(1));
			}
		}
	}

	/**
	 * Initialize the extension system with TUI-based UI context.
	 */
	private async bindCurrentSessionExtensions(): Promise<void> {
		const uiContext = this.createExtensionUIContext();
		await this.session.bindExtensions({
			uiContext,
			mode: "tui",
			abortHandler: () => {
				this.restoreQueuedMessagesToEditor({ abort: true });
			},
			commandContextActions: {
				waitForIdle: () => this.session.waitForIdle(),
				newSession: async (options) => {
					this.clearStatusIndicator();
					try {
						return await this.runtimeHost.newSession(options);
					} catch (error: unknown) {
						return this.handleFatalRuntimeError(t("error.createSession"), error);
					}
				},
				fork: async (entryId, options) => {
					try {
						const result = await this.runtimeHost.fork(entryId, options);
						if (!result.cancelled) {
							this.editor.setText(result.selectedText ?? "");
							this.showStatus(t("status.forked"));
						}
						return { cancelled: result.cancelled };
					} catch (error: unknown) {
						return this.handleFatalRuntimeError(t("error.forkSession"), error);
					}
				},
				navigateTree: async (targetId, options) => {
					const result = await this.session.navigateTree(targetId, {
						summarize: options?.summarize,
						customInstructions: options?.customInstructions,
						replaceInstructions: options?.replaceInstructions,
						label: options?.label,
					});
					if (result.cancelled) {
						return { cancelled: true };
					}

					this.chatContainer.clear();
					this.renderInitialMessages();
					if (result.editorText && !this.editor.getText().trim()) {
						this.editor.setText(result.editorText);
					}
					this.showStatus(t("status.navigated"));
					void this.flushCompactionQueue({ willRetry: false });
					return { cancelled: false };
				},
				switchSession: async (sessionPath, options) => {
					return this.handleResumeSession(sessionPath, options);
				},
				reload: async () => {
					await this.handleReloadCommand();
				},
			},
			shutdownHandler: () => {
				this.shutdownRequested = true;
				if (this.session.isIdle) {
					void this.shutdown();
				}
			},
			onError: (error) => {
				this.showExtensionError(error.extensionPath, error.error, error.stack);
			},
		});

		setRegisteredThemes(this.session.resourceLoader.getThemes().themes);
		this.setupAutocompleteProvider();

		const extensionRunner = this.session.extensionRunner;
		this.setupExtensionShortcuts(extensionRunner);
		this.showLoadedResources({ force: false, showDiagnosticsWhenQuiet: true });
		this.showStartupNoticesIfNeeded();
	}

	private applyFullscreenScrollbarSetting(): void {
		this.transcriptScrollView?.setScrollbar(this.settingsManager.getFullscreenScrollbar());
	}

	/** Lets extension images use the PNG transcoder; tool results register it themselves. */
	private ensurePngTranscoder(): void {
		ensurePngTranscoder(() => {
			this.ui.invalidate();
			this.ui.requestRender();
		});
	}

	private applyRuntimeSettings(): void {
		setCapabilityOverrides(this.settingsManager.getTerminalCapabilityOverrides());
		this.ensurePngTranscoder();
		configureHttpDispatcher(this.settingsManager.getHttpIdleTimeoutMs());
		this.applyFullscreenScrollbarSetting();
		if (this.renderer instanceof TuiAltScreen) {
			this.renderer.setCopyOnSelect(this.settingsManager.getFullscreenCopyOnSelect());
			this.renderer.setWheelScrollLines(this.settingsManager.getFullscreenWheelScrollLines());
		}
		this.footer.setSession(this.session);
		this.footer.setAutoCompactEnabled(this.session.autoCompactionEnabled);
		this.footerDataProvider.setCwd(this.sessionManager.getCwd());
		this.hideThinkingBlock = this.settingsManager.getHideThinkingBlock();
		this.outputPad = this.settingsManager.getOutputPad();
		this.ui.setShowHardwareCursor(this.settingsManager.getShowHardwareCursor());
		const clearOnShrink = this.settingsManager.getClearOnShrink();
		this.ui.setClearOnShrink(clearOnShrink);
		if (!clearOnShrink && !this.activeStatusIndicator) {
			this.statusContainer.clear();
		}
		const editorPaddingX = this.settingsManager.getEditorPaddingX();
		const autocompleteMaxVisible = this.settingsManager.getAutocompleteMaxVisible();
		this.defaultEditor.setPaddingX(editorPaddingX);
		this.defaultEditor.setAutocompleteMaxVisible(autocompleteMaxVisible);
		if (this.editor !== this.defaultEditor) {
			this.editor.setPaddingX?.(editorPaddingX);
			this.editor.setAutocompleteMaxVisible?.(autocompleteMaxVisible);
		}
	}

	private async rebindCurrentSession(options: { renderBeforeBind?: boolean } = {}): Promise<void> {
		// A replaced session has no child transcript behind the read-only view any more.
		this.closeAgentView();
		const session = this.session;

		this.unsubscribe?.();
		this.unsubscribe = undefined;
		this.programStatus.reset();
		this.applyRuntimeSettings();

		this.bindOrchestratorPanel();
		this.orchestratorPanel?.refresh();

		if (options.renderBeforeBind) {
			this.renderCurrentSessionState();
			this.subscribeToAgent();
		}

		await this.bindCurrentSessionExtensions();

		if (this.session !== session) {
			return;
		}

		if (!options.renderBeforeBind) {
			this.subscribeToAgent();
		}

		await this.updateAvailableProviderCount();
		this.updateEditorBorderColor();
		this.updateTerminalTitle();
	}

	private async handleFatalRuntimeError(prefix: string, error: unknown): Promise<never> {
		const message = error instanceof Error ? error.message : String(error);
		const fatalMessage = `${prefix}: ${message}`;
		this.showError(fatalMessage);
		const extensionHint = this.getCrashExtensionHint(error);
		if (extensionHint) {
			this.chatContainer.addChild(new ThemedText(() => theme.fg("warning", extensionHint), this.outputPad, 0));
		}
		if (this.recordCrash("fatal_error", error)) {
			const instructions = this.crashReportInstructions();
			this.chatContainer.addChild(new ThemedText(() => theme.fg("muted", instructions), this.outputPad, 0));
		}
		stopThemeWatcher();
		this.stop();
		process.stderr.write(`${fatalMessage}\n`);
		process.exit(1);
	}

	private getCrashExtensionHint(error: unknown): string | undefined {
		try {
			return formatCrashExtensionHint(
				findExtensionStackMatches(
					error instanceof Error ? error.stack : undefined,
					this.session.resourceLoader.getExtensions().extensions,
				),
			);
		} catch {
			return undefined;
		}
	}

	/** Persist a crash so the next start can point the user at `/bug`. Returns false when nothing was written. */
	private recordCrash(kind: "uncaught_exception" | "fatal_error", error: unknown): boolean {
		try {
			return (
				recordCrash({
					kind,
					error,
					sessionFile: this.session.sessionFile,
					cwd: this.session.sessionManager.getCwd(),
				}) !== undefined
			);
		} catch {
			return false;
		}
	}

	private crashReportInstructions(): string {
		const resume = this.session.sessionFile
			? t("crash.reportResume", { command: `${APP_NAME} -r` })
			: t("crash.reportStart", { app: APP_NAME });
		return t("crash.report", { resume });
	}

	private suggestBugReport(): void {
		if (this.bugReportHintShown) return;
		this.bugReportHintShown = true;
		this.chatContainer.addChild(
			new ThemedText(
				() => theme.fg("muted", `If this looks like a ${APP_NAME} bug, /bug sends a report to the developers.`),
				this.outputPad,
				0,
			),
		);
		this.ui.requestRender();
	}

	private maybeSuggestBugReport(message: AssistantMessage): void {
		if (message.stopReason !== "error" || isRetryableAssistantError(message)) return;
		if (/\b(?:abort(?:ed)?|cancel(?:l?ed)?)\b/i.test(message.errorMessage ?? "")) return;
		if (this.maybeShowInstallChangeWarning()) return;
		this.suggestBugReport();
	}

	/**
	 * After an error, check whether an update replaced or removed this install while the session ran.
	 * Code loaded on demand then fails with missing modules until restart (#10439). Returns true when
	 * the install changed.
	 */
	private maybeShowInstallChangeWarning(): boolean {
		if (this.installChangeWarningShown) return true;
		const change = detectInstallChange();
		if (!change) return false;
		this.installChangeWarningShown = true;
		const cause =
			change.kind === "updated"
				? t("warning.installChangedUpdated", {
						app: APP_NAME,
						version: change.version,
						current: VERSION,
					})
				: t("warning.installChangedRemoved", { app: APP_NAME });
		const resumeCommand = formatResumeCommand(this.sessionManager);
		const restart = resumeCommand
			? t("warning.restartWith", { command: resumeCommand })
			: t("warning.restartApp", { app: APP_NAME });
		this.showWarning(t("warning.installChangedBody", { cause, restart }));
		return true;
	}

	private renderCurrentSessionState(): void {
		this.loadedResourcesContainer.clear();
		this.chatContainer.clear();
		this.conversationStarted = false;
		this.submittedUserMessage = undefined;
		this.pendingMessagesContainer.clear();
		this.compactionQueuedMessages = [];
		this.streamingComponent = undefined;
		this.streamingMessage = undefined;
		this.pendingTools.clear();
		this.toolUpdateAccumulator.clear();
		this.renderInitialMessages();
	}

	/**
	 * Get a registered tool definition by name (for custom rendering).
	 */
	/**
	 * Extension-registered definition, falling back to the built-in one. The renderer components take
	 * whatever this returns, so they never reach into the tool registry themselves.
	 */
	private getRegisteredToolDefinition(toolName: string) {
		return this.session.extensionRunner.resolveToolRenderers(toolName, () =>
			withBuiltInRenderers(toolName, this.session.getToolDefinition(toolName)),
		);
	}

	private getMarkdownTransformers(): MarkdownTransformer[] {
		return [this.mermaidMarkdownTransformer, ...this.session.extensionRunner.getMarkdownTransformers()];
	}

	/**
	 * Set up keyboard shortcuts registered by extensions.
	 */
	private setupExtensionShortcuts(extensionRunner: ExtensionRunner): void {
		const shortcuts = extensionRunner.getShortcuts(this.keybindings.getEffectiveConfig());
		if (shortcuts.size === 0) return;

		// Create a context for shortcut handlers
		const createContext = (): ExtensionContext => ({
			ui: this.createExtensionUIContext(),
			mode: "tui",
			hasUI: true,
			cwd: this.sessionManager.getCwd(),
			sessionManager: this.sessionManager,
			modelRegistry: extensionRunner.getModelRegistry(),
			model: this.session.model,
			scopedModels: this.session.scopedModels,
			thinkingLevel: this.session.thinkingLevel,
			isIdle: () => this.session.isIdle,
			isProjectTrusted: () => this.settingsManager.isProjectTrusted(),
			signal: this.session.agent.signal,
			abort: () => {
				this.restoreQueuedMessagesToEditor({ abort: true });
			},
			hasPendingMessages: () => this.session.pendingMessageCount > 0,
			shutdown: () => {
				this.shutdownRequested = true;
			},
			getContextUsage: () => this.session.getContextUsage(),
			compact: (options) => {
				void (async () => {
					try {
						const result = await this.session.compact(options?.customInstructions);
						options?.onComplete?.(result);
					} catch (error) {
						const err = error instanceof Error ? error : new Error(String(error));
						options?.onError?.(err);
					}
				})();
			},
			getSystemPrompt: () => this.session.systemPrompt,
		});

		// Set up the extension shortcut handler on the default editor
		this.defaultEditor.onExtensionShortcut = (data: string) => {
			for (const [shortcutStr, shortcut] of shortcuts) {
				// Cast to KeyId - extension shortcuts use the same format
				if (matchesKey(data, shortcutStr as KeyId)) {
					// Run handler async, don't block input
					Promise.resolve(shortcut.handler(createContext())).catch((err) => {
						this.showError(
							t("error.shortcutHandler", { error: err instanceof Error ? err.message : String(err) }),
						);
					});
					return true;
				}
			}
			return false;
		};
	}

	/**
	 * Set extension status text in the footer.
	 */
	private setExtensionStatus(key: string, text: string | undefined): void {
		this.footerDataProvider.setExtensionStatus(key, text);
		this.ui.requestRender();
	}

	private updateGoalStatus(): void {
		this.setExtensionStatus("goal", this.session.getGoalStatusLine());
	}

	private setEditorWorkingStatusIndicator(indicator: StatusIndicator | undefined): boolean {
		this.defaultEditor.setWorkingStatusIndicator(undefined);
		if (!isEmbeddedStatus(this.editor)) return false;
		this.editor.setWorkingStatusIndicator(indicator);
		return true;
	}

	private showStatusIndicator(indicator: StatusIndicator): void {
		this.activeStatusIndicator?.dispose();
		this.activeStatusIndicator = indicator;
		this.activeWorkingIndicatorEmbedded = false;
		this.statusContainer.clear();
		this.setEditorWorkingStatusIndicator(undefined);
		if (this.setEditorWorkingStatusIndicator(indicator)) {
			this.activeWorkingIndicatorEmbedded = true;
			return;
		}
		this.statusContainer.addChild(indicator);
	}

	private clearStatusIndicator(kind?: StatusIndicator["kind"]): void {
		if (kind && this.activeStatusIndicator?.kind !== kind) {
			return;
		}
		const clearedIndicator = this.activeStatusIndicator;
		const clearedIndicatorWasEmbedded = this.activeWorkingIndicatorEmbedded;
		clearedIndicator?.dispose();
		this.activeStatusIndicator = undefined;
		this.activeWorkingIndicatorEmbedded = false;
		this.statusContainer.clear();
		this.setEditorWorkingStatusIndicator(undefined);
		if (
			clearedIndicator &&
			!clearedIndicatorWasEmbedded &&
			this.options.tuiMode === "regular" &&
			this.ui.getClearOnShrink()
		) {
			this.statusContainer.addChild(this.idleStatus);
		}
	}

	private showWorkingStatusIndicator(): void {
		const colorFn = isEmbeddedStatus(this.editor)
			? (text: string) =>
					(this.editor.borderColor ?? theme.getThinkingBorderColor(this.session.thinkingLevel || "off"))(text)
			: undefined;
		this.showStatusIndicator(
			new WorkingStatusIndicator(
				this.ui,
				this.workingMessage ?? this.defaultWorkingMessage,
				this.workingIndicatorOptions,
				colorFn,
			),
		);
	}

	private setWorkingVisible(visible: boolean): void {
		this.workingVisible = visible;
		if (!visible) {
			this.clearStatusIndicator("working");
			this.ui.requestRender();
			return;
		}
		if (this.session.isStreaming && this.activeStatusIndicator?.kind !== "working") {
			this.showWorkingStatusIndicator();
		}
		this.ui.requestRender();
	}

	private setWorkingIndicator(options?: WorkingIndicatorOptions): void {
		this.workingIndicatorOptions = options;
		if (this.activeStatusIndicator?.kind === "working") {
			this.activeStatusIndicator.setIndicator(options);
		}
		this.ui.requestRender();
	}

	private setHiddenThinkingLabel(label?: string): void {
		this.hiddenThinkingLabelOverride = label;
		for (const child of chatComponents(this.chatContainer)) {
			if (child instanceof AssistantMessageComponent) {
				child.setHiddenThinkingLabel(this.hiddenThinkingLabel);
			}
		}
		if (this.streamingComponent) {
			this.streamingComponent.setHiddenThinkingLabel(this.hiddenThinkingLabel);
		}
		this.ui.requestRender();
	}

	/**
	 * Set an extension widget (string array or custom component).
	 */
	private setExtensionWidget(
		key: string,
		content: string[] | ((tui: TUI, thm: Theme) => Component & { dispose?(): void }) | undefined,
		options?: ExtensionWidgetOptions,
	): void {
		const placement = options?.placement ?? "aboveEditor";
		const removeExisting = (map: Map<string, Component & { dispose?(): void }>) => {
			const existing = map.get(key);
			if (existing?.dispose) existing.dispose();
			map.delete(key);
		};

		removeExisting(this.extensionWidgetsAbove);
		removeExisting(this.extensionWidgetsBelow);

		if (content === undefined) {
			this.renderWidgets();
			return;
		}

		let component: Component & { dispose?(): void };

		if (Array.isArray(content)) {
			// Wrap string array in a Container with Text components
			const container = new Container();
			for (const line of content.slice(0, InteractiveMode.MAX_WIDGET_LINES)) {
				container.addChild(new Text(line, 1, 0));
			}
			if (content.length > InteractiveMode.MAX_WIDGET_LINES) {
				container.addChild(new ThemedText(() => theme.fg("muted", "... (widget truncated)"), 1, 0));
			}
			component = container;
		} else {
			// Factory function - create component
			component = content(this.ui, theme);
		}

		const targetMap = placement === "belowEditor" ? this.extensionWidgetsBelow : this.extensionWidgetsAbove;
		targetMap.set(key, component);
		this.renderWidgets();
	}

	private clearExtensionWidgets(): void {
		for (const widget of this.extensionWidgetsAbove.values()) {
			widget.dispose?.();
		}
		for (const widget of this.extensionWidgetsBelow.values()) {
			widget.dispose?.();
		}
		this.extensionWidgetsAbove.clear();
		this.extensionWidgetsBelow.clear();
		this.renderWidgets();
	}

	private resetExtensionUI(): void {
		if (this.extensionDialogs.length > 0) {
			for (const dialog of this.extensionDialogs) {
				dialog.component.dispose?.();
			}
			this.extensionDialogs = [];
			this.showTopExtensionDialog();
		}
		this.ui.hideOverlay();
		this.clearExtensionTerminalInputListeners();
		this.setExtensionFooter(undefined);
		this.setExtensionHeader(undefined);
		this.clearExtensionWidgets();
		this.footerDataProvider.clearExtensionStatuses();
		this.footer.invalidate();
		this.autocompleteProviderWrappers = [];
		this.setCustomEditorComponent(undefined);
		this.setupAutocompleteProvider();
		this.defaultEditor.onExtensionShortcut = undefined;
		this.updateTerminalTitle();
		this.workingMessage = undefined;
		this.workingVisible = true;
		this.setWorkingIndicator();
		if (this.activeStatusIndicator?.kind === "working") {
			this.activeStatusIndicator.setMessage(
				t("status.workingWithInterrupt", {
					message: this.defaultWorkingMessage,
					key: keyText("app.interrupt"),
				}),
			);
		}
		this.setHiddenThinkingLabel();
	}

	// Maximum total widget lines to prevent viewport overflow
	private static readonly MAX_WIDGET_LINES = 10;

	/**
	 * Render all extension widgets to the widget container.
	 */
	private renderWidgets(): void {
		if (!this.widgetContainerAbove || !this.widgetContainerBelow) return;
		this.renderWidgetContainer(this.widgetContainerAbove, this.extensionWidgetsAbove, true, true);
		this.renderWidgetContainer(this.widgetContainerBelow, this.extensionWidgetsBelow, false, false);
		this.ui.requestRender();
	}

	private renderWidgetContainer(
		container: Container,
		widgets: Map<string, Component & { dispose?(): void }>,
		spacerWhenEmpty: boolean,
		leadingSpacer: boolean,
	): void {
		container.clear();

		if (widgets.size === 0) {
			if (spacerWhenEmpty) {
				container.addChild(new Spacer(1));
			}
			return;
		}

		if (leadingSpacer) {
			container.addChild(new Spacer(1));
		}
		for (const component of widgets.values()) {
			container.addChild(component);
		}
	}

	/**
	 * Set a custom footer component, or restore the built-in footer.
	 */
	private setExtensionFooter(
		factory:
			| ((tui: TUI, thm: Theme, footerData: ReadonlyFooterDataProvider) => Component & { dispose?(): void })
			| undefined,
	): void {
		// Dispose existing custom footer
		if (this.customFooter?.dispose) {
			this.customFooter.dispose();
		}

		this.footerContainer.clear();
		if (factory) {
			// Create and add custom footer, passing the data provider
			this.customFooter = factory(this.ui, theme, this.footerDataProvider);
			this.footerContainer.addChild(this.customFooter);
		} else {
			// Restore built-in footer
			this.customFooter = undefined;
			this.footerContainer.addChild(this.footer);
		}

		this.ui.requestRender();
	}

	/**
	 * Set a custom header component, or restore the built-in header.
	 */
	private setExtensionHeader(factory: ((tui: TUI, thm: Theme) => Component & { dispose?(): void }) | undefined): void {
		// Header may not be initialized yet if called during early initialization
		if (!this.builtInHeader) {
			return;
		}

		// Dispose existing custom header
		if (this.customHeader?.dispose) {
			this.customHeader.dispose();
		}

		// Find the index of the current header in the header container
		const currentHeader = this.customHeader || this.builtInHeader;
		const index = this.headerContainer.children.indexOf(currentHeader);

		if (factory) {
			// Create and add custom header
			this.customHeader = factory(this.ui, theme);
			if (isExpandable(this.customHeader)) {
				this.customHeader.setExpanded(this.toolOutputExpanded);
			}
			if (index !== -1) {
				this.headerContainer.children[index] = this.customHeader;
			} else {
				// If not found (e.g. builtInHeader was never added), add at the top
				this.headerContainer.children.unshift(this.customHeader);
			}
		} else {
			// Restore built-in header
			this.customHeader = undefined;
			if (isExpandable(this.builtInHeader)) {
				this.builtInHeader.setExpanded(this.toolOutputExpanded);
			}
			if (index !== -1) {
				this.headerContainer.children[index] = this.builtInHeader;
			}
		}

		this.ui.requestRender();
	}

	private addExtensionTerminalInputListener(
		handler: (data: string) => { consume?: boolean; data?: string } | undefined,
	): () => void {
		const subscription = { handler, unsubscribe: this.ui.addInputListener(handler) };
		this.extensionTerminalInputSubscriptions.add(subscription);
		return () => {
			subscription.unsubscribe();
			this.extensionTerminalInputSubscriptions.delete(subscription);
		};
	}

	private rebindExtensionTerminalInputListeners(): void {
		for (const subscription of this.extensionTerminalInputSubscriptions) {
			subscription.unsubscribe();
			subscription.unsubscribe = this.ui.addInputListener(subscription.handler);
		}
	}

	/** Re-subscribe the resize handler after the renderer is replaced. */
	private rebindResizeListener(): void {
		this.unsubscribeResize?.();
		this.unsubscribeResize = this.ui.onResize(() => this.syncSidebarFocus());
	}

	private rebindFocusInputListener(): void {
		this.unsubscribeFocusInput?.();
		this.terminalFocused = true;
		this.unsubscribeFocusInput = this.ui.addInputListener((data) => this.handleFocusInput(data));
	}

	private clearExtensionTerminalInputListeners(): void {
		for (const subscription of this.extensionTerminalInputSubscriptions) subscription.unsubscribe();
		this.extensionTerminalInputSubscriptions.clear();
	}

	/**
	 * Create the ExtensionUIContext for extensions.
	 */
	private createProjectTrustContext(cwd: string): ProjectTrustContext {
		const ui = this.createExtensionUIContext();
		return {
			cwd,
			mode: "tui",
			hasUI: true,
			ui: {
				select: ui.select,
				confirm: ui.confirm,
				input: ui.input,
				notify: ui.notify,
			},
		};
	}

	private createExtensionUIContext(): ExtensionUIContext {
		return {
			select: (title, options, opts) => this.showExtensionSelector(title, options, opts),
			confirm: (title, message, opts) => this.showExtensionConfirm(title, message, opts),
			input: (title, placeholder, opts) => this.showExtensionInput(title, placeholder, opts),
			ask: (questions, opts) => this.showExtensionAsk(questions, opts),
			notify: (message, type) => this.showExtensionNotify(message, type),
			onTerminalInput: (handler) => this.addExtensionTerminalInputListener(handler),
			setStatus: (key, text) => this.setExtensionStatus(key, text),
			setWorkingMessage: (message) => {
				this.workingMessage = message;
				if (this.activeStatusIndicator?.kind === "working") {
					this.activeStatusIndicator.setMessage(message ?? this.defaultWorkingMessage);
				}
			},
			setWorkingVisible: (visible) => this.setWorkingVisible(visible),
			setWorkingIndicator: (options) => this.setWorkingIndicator(options),
			setHiddenThinkingLabel: (label) => this.setHiddenThinkingLabel(label),
			setWidget: (key, content, options) => this.setExtensionWidget(key, content, options),
			setFooter: (factory) => this.setExtensionFooter(factory),
			setHeader: (factory) => this.setExtensionHeader(factory),
			setTitle: (title) => this.ui.terminal.setTitle(title),
			custom: (factory, options) => this.showExtensionCustom(factory, options),
			pasteToEditor: (text) => this.editor.handleInput(`\x1b[200~${text}\x1b[201~`),
			setEditorText: (text) => this.editor.setText(text),
			getEditorText: () => this.editor.getExpandedText?.() ?? this.editor.getText(),
			editor: (title, prefill) => this.showExtensionEditor(title, prefill),
			addAutocompleteProvider: (factory) => {
				this.autocompleteProviderWrappers.push(factory);
				this.setupAutocompleteProvider();
			},
			setEditorComponent: (factory) => this.setCustomEditorComponent(factory),
			getEditorComponent: () => this.editorComponentFactory,
			get theme() {
				return theme;
			},
			getAllThemes: () => getAvailableThemesWithPaths(),
			getTheme: (name) => getThemeByName(name),
			setTheme: (themeOrName) => {
				if (themeOrName instanceof Theme) {
					return this.themeController.setThemeInstance(themeOrName);
				}
				const result = this.themeController.setThemeName(themeOrName);
				if (result.success) {
					if (this.settingsManager.getTheme() !== themeOrName) {
						this.settingsManager.setTheme(themeOrName);
					}
				}
				return result;
			},
			getToolsExpanded: () => this.toolOutputExpanded,
			setToolsExpanded: (expanded) => this.setToolsExpanded(expanded),
		};
	}

	/**
	 * Show the question prompt for `ctx.ui.ask()`.
	 */
	private showExtensionAsk(
		questions: AskQuestion[],
		opts?: ExtensionUIDialogOptions,
	): Promise<string[][] | undefined> {
		return this.showExtensionCustom<string[][] | undefined>(
			(tui, theme, _keybindings, done) => createAskPrompt(tui, theme, questions, done, opts),
			{ blocked: { kind: "question", message: questions[0]?.question ?? t("common.question") } },
		);
	}

	/**
	 * Show an extension dialog in the editor slot.
	 * Dialogs form a stack: a new dialog hides the visible one, and closing the visible dialog shows
	 * the previous one again. Every dialog stays answerable, so no dialog promise is left pending,
	 * and dialogs opened from inside another dialog (for example a confirm from a custom component) work.
	 */
	private pushExtensionDialog(
		component: ExtensionDialogComponent,
		blocked?: BlockedStatus,
		options: { coexist?: boolean } = {},
	): void {
		this.disposeActiveSelector();
		this.extensionDialogs.push({ component, blocked, ...(options.coexist === true ? { coexist: true } : {}) });
		this.showTopExtensionDialog();
	}

	/** Remove an extension dialog. If it was visible, show the previous dialog or the editor. */
	private removeExtensionDialog(component: ExtensionDialogComponent): void {
		const index = this.extensionDialogs.findIndex((dialog) => dialog.component === component);
		if (index === -1) return;
		this.extensionDialogs.splice(index, 1);
		if (index === this.extensionDialogs.length) this.showTopExtensionDialog();
	}

	private showTopExtensionDialog(): void {
		const top = this.extensionDialogs.at(-1);
		if (top && !this.agentView && !this.pendingView) {
			// Nothing else owns the pane: the dialog is installed into the editor slot and immediately
			// takes the keyboard.
			this.setEditorSlot(top.component, top.component, { keepEditor: top.coexist === true });
		} else {
			// While a child-transcript or pending view is open the dialog parks: it stays in the stack
			// unrendered and unfocused, and restoreEditorSlot installs it once the user returns to the
			// root chat, so the view is never interrupted mid-read.
			this.restoreEditorSlot();
		}
		this.programStatus.setBlocked("extension-dialog", top?.blocked);
		this.ui.requestRender();
	}

	/**
	 * Show a selector for extensions.
	 */
	private showExtensionSelector(
		title: string,
		options: string[],
		opts?: ExtensionUIDialogOptions & { coexistDialog?: boolean },
		blocked: BlockedStatus = { kind: "question", message: title },
	): Promise<string | undefined> {
		return new Promise((resolve) => {
			if (opts?.signal?.aborted) {
				resolve(undefined);
				return;
			}

			const finish = (option: string | undefined) => {
				opts?.signal?.removeEventListener("abort", onAbort);
				selector.dispose();
				this.removeExtensionDialog(selector);
				resolve(option);
			};
			const onAbort = () => finish(undefined);
			opts?.signal?.addEventListener("abort", onAbort, { once: true });

			const selector = new ExtensionSelectorComponent(
				title,
				options,
				(option) => finish(option),
				() => finish(undefined),
				{ tui: this.ui, timeout: opts?.timeout, onToggleToolsExpanded: () => this.toggleToolOutputExpansion() },
			);
			this.pushExtensionDialog(selector, blocked, { coexist: opts?.coexistDialog === true });
		});
	}

	/**
	 * Show a confirmation dialog for extensions.
	 */
	private async showExtensionConfirm(
		title: string,
		message: string,
		opts?: ExtensionUIDialogOptions,
	): Promise<boolean> {
		const yes = t("common.yesLabel");
		const no = t("common.noLabel");
		const result = await this.showExtensionSelector(
			`${title}\n${message}`,
			[yes, no],
			{ ...opts, coexistDialog: true },
			{
				kind: "permission",
				message: title,
			},
		);
		return result === yes;
	}

	private async promptForMissingSessionCwd(error: MissingSessionCwdError): Promise<string | undefined> {
		const confirmed = await this.showExtensionConfirm(
			t("dialog.sessionCwdNotFound"),
			formatMissingSessionCwdPrompt(error.issue),
		);
		return confirmed ? error.issue.fallbackCwd : undefined;
	}

	/**
	 * Show a text input for extensions.
	 */
	private showExtensionInput(
		title: string,
		placeholder?: string,
		opts?: ExtensionUIDialogOptions,
	): Promise<string | undefined> {
		return new Promise((resolve) => {
			if (opts?.signal?.aborted) {
				resolve(undefined);
				return;
			}

			const finish = (value: string | undefined) => {
				opts?.signal?.removeEventListener("abort", onAbort);
				input.dispose();
				this.removeExtensionDialog(input);
				resolve(value);
			};
			const onAbort = () => finish(undefined);
			opts?.signal?.addEventListener("abort", onAbort, { once: true });

			const input = new ExtensionInputComponent(
				title,
				placeholder,
				(value) => finish(value),
				() => finish(undefined),
				{ tui: this.ui, timeout: opts?.timeout },
			);
			this.pushExtensionDialog(input, { kind: "question", message: title });
		});
	}

	/**
	 * Show a multi-line editor for extensions (with Ctrl+G support).
	 */
	private showExtensionEditor(title: string, prefill?: string): Promise<string | undefined> {
		return new Promise((resolve) => {
			const finish = (value: string | undefined) => {
				this.removeExtensionDialog(editor);
				resolve(value);
			};
			const editor = new ExtensionEditorComponent(
				this.ui,
				this.keybindings,
				title,
				prefill,
				(value) => finish(value),
				() => finish(undefined),
				undefined,
				this.settingsManager.getExternalEditorCommand(),
			);
			this.pushExtensionDialog(editor, { kind: "question", message: title });
		});
	}

	/**
	 * Set a custom editor component from an extension.
	 * Pass undefined to restore the default editor.
	 */
	private setCustomEditorComponent(factory: EditorFactory | undefined): void {
		this.editorComponentFactory = factory;

		// Save text from current editor before switching
		const currentText = this.editor.getText();
		const previousEditor = this.editor;
		const previousFocus = this.ui.getFocusedComponent();

		// An open extension dialog keeps the editor slot; the new editor is shown when the last dialog closes.
		const dialogOpen = this.extensionDialogs.length > 0;
		if (!dialogOpen) this.disposeActiveSelector();

		if (factory) {
			// Create the custom editor with tui, theme, and keybindings
			const newEditor = factory(this.ui, getEditorTheme(), this.keybindings);
			this.configureEditorSelection(newEditor);

			// Wire up callbacks from the default editor
			newEditor.onSubmit = this.defaultEditor.onSubmit;
			newEditor.onChange = this.defaultEditor.onChange;

			// Copy text from previous editor
			newEditor.setText(currentText);

			// Copy appearance settings if supported
			if (newEditor.borderColor !== undefined) {
				newEditor.borderColor = this.defaultEditor.borderColor;
			}
			if (newEditor.setPaddingX !== undefined) {
				newEditor.setPaddingX(this.defaultEditor.getPaddingX());
			}
			if (newEditor.setAutocompleteMaxVisible !== undefined) {
				newEditor.setAutocompleteMaxVisible(this.defaultEditor.getAutocompleteMaxVisible());
			}

			// Set autocomplete if supported
			if (newEditor.setAutocompleteProvider && this.autocompleteProvider) {
				newEditor.setAutocompleteProvider(this.autocompleteProvider);
			}

			// If extending CustomEditor, copy app-level handlers
			// Use duck typing since instanceof fails across jiti module boundaries
			const customEditor = newEditor as unknown as Record<string, unknown>;
			if ("actionHandlers" in customEditor && customEditor.actionHandlers instanceof Map) {
				if (!customEditor.onEscape) {
					customEditor.onEscape = () => this.defaultEditor.onEscape?.();
				}
				if (!customEditor.onCtrlD) {
					customEditor.onCtrlD = () => this.defaultEditor.onCtrlD?.();
				}
				if (!customEditor.onPasteImage) {
					customEditor.onPasteImage = () => this.defaultEditor.onPasteImage?.();
				}
				if (!customEditor.onExtensionShortcut) {
					customEditor.onExtensionShortcut = (data: string) => this.defaultEditor.onExtensionShortcut?.(data);
				}
				// Copy action handlers (clear, suspend, model switching, etc.)
				for (const [action, handler] of this.defaultEditor.actionHandlers) {
					(customEditor.actionHandlers as Map<string, () => void>).set(action, handler);
				}
			}

			this.editor = newEditor;
		} else {
			// Restore default editor with text from custom editor
			this.defaultEditor.setText(currentText);
			this.editor = this.defaultEditor;
		}

		// A confirmation sharing the slot stays visible across the swap: reinstall the pair so the new
		// editor is children[0], and keep focus wherever it was before the editor was replaced. A
		// coexist entry only exists while a dialog is open, so this never runs for the plain editor.
		if (dialogOpen) {
			const coexistingConfirm = this.coexistingConfirmDialog();
			if (coexistingConfirm) {
				const focus =
					previousFocus === previousEditor
						? this.editor
						: previousFocus === coexistingConfirm.component
							? coexistingConfirm.component
							: (previousFocus ?? this.editor);
				this.setEditorSlot(coexistingConfirm.component, focus, { keepEditor: true });
			}
		}
		if (!dialogOpen) this.restoreEditorSlot();
		if (this.activeStatusIndicator) {
			this.statusContainer.clear();
			this.activeWorkingIndicatorEmbedded = this.setEditorWorkingStatusIndicator(this.activeStatusIndicator);
			if (!this.activeWorkingIndicatorEmbedded) {
				this.statusContainer.addChild(this.activeStatusIndicator);
			}
		}
		this.ui.requestRender();
	}

	/**
	 * Show a notification for extensions.
	 */
	private showExtensionNotify(message: string, type?: "info" | "warning" | "error"): void {
		if (type === "error") {
			this.showError(message);
		} else if (type === "warning") {
			this.showWarning(message);
		} else {
			this.showStatus(message);
		}
	}

	/** Show a custom component with keyboard focus. Overlay mode renders on top of existing content. */
	private async showExtensionCustom<T>(
		factory: (
			tui: TUI,
			theme: Theme,
			keybindings: KeybindingsManager,
			done: (result: T) => void,
		) => (Component & { dispose?(): void }) | Promise<Component & { dispose?(): void }>,
		options?: {
			overlay?: boolean;
			overlayOptions?: OverlayOptions | (() => OverlayOptions);
			onHandle?: (handle: OverlayHandle) => void;
			blocked?: BlockedStatus;
		},
	): Promise<T> {
		const savedText = this.editor.getText();
		const isOverlay = options?.overlay ?? false;

		return new Promise((resolve, reject) => {
			let component: ExtensionDialogComponent | undefined;
			let overlayHandle: OverlayHandle | undefined;
			let closed = false;

			const restoreEditor = () => {
				if (component) this.removeExtensionDialog(component);
				this.editor.setText(savedText);
				this.ui.requestRender();
			};

			const close = (result: T) => {
				if (closed) return;
				closed = true;
				// Remove this overlay, not the topmost one: another overlay may have opened above it.
				if (isOverlay) overlayHandle?.hide();
				else restoreEditor();
				// Note: both branches above already call requestRender
				resolve(result);
				try {
					component?.dispose?.();
				} catch {
					/* ignore dispose errors */
				}
			};

			Promise.resolve(factory(this.ui, theme, this.keybindings, close))
				.then((c) => {
					if (closed) return;
					component = c;
					if (isOverlay) {
						// Resolve overlay options - can be static or dynamic function
						const resolveOptions = (): OverlayOptions | undefined => {
							if (options?.overlayOptions) {
								const opts =
									typeof options.overlayOptions === "function"
										? options.overlayOptions()
										: options.overlayOptions;
								return opts;
							}
							// Fallback: use component's width property if available
							const w = (c as { width?: number }).width;
							return w ? { width: w } : undefined;
						};
						overlayHandle = this.ui.showOverlay(c, resolveOptions());
						// Expose handle to caller for visibility control
						options?.onHandle?.(overlayHandle);
					} else {
						this.pushExtensionDialog(c, options?.blocked);
					}
				})
				.catch((err) => {
					if (closed) return;
					if (!isOverlay) restoreEditor();
					reject(err);
				});
		});
	}

	/**
	 * Show an extension error in the UI.
	 */
	private showExtensionError(extensionPath: string, error: string, stack?: string): void {
		const errorMsg = `Extension "${extensionPath}" error: ${error}`;
		const errorText = new ThemedText(() => theme.fg("error", errorMsg), 1, 0);
		this.chatContainer.addChild(errorText);
		if (stack) {
			// Show stack trace in dim color, indented
			const stackLines = stack.split("\n").slice(1); // Skip first line (duplicates error message)
			if (stackLines.length > 0) {
				const renderStack = () => stackLines.map((line) => theme.fg("dim", `  ${line.trim()}`)).join("\n");
				this.chatContainer.addChild(new ThemedText(renderStack, 1, 0));
			}
		}
		this.ui.requestRender();
	}

	// =========================================================================
	// Key Handlers
	// =========================================================================

	private setupKeyHandlers(): void {
		// Set up handlers on defaultEditor - they use this.editor for text access
		// so they work correctly regardless of which editor is active
		this.defaultEditor.onEscape = () => {
			// ESC always stops the orchestrator's (root session's) own turn, whatever the sidebar has
			// selected; a sub agent is cancelled with its own key from the sidebar. Bash and the
			// double-escape navigation follow as before.
			if (this.session.isStreaming) {
				this.restoreQueuedMessagesToEditor({ abort: true });
			} else if (this.session.isBashRunning) {
				this.session.abortBash();
			} else if (this.isBashMode) {
				this.editor.setText("");
				this.isBashMode = false;
				this.updateEditorBorderColor();
			} else if (!this.editor.getText().trim()) {
				// Double-escape with empty editor triggers /tree, /fork, or nothing based on setting
				const action = this.settingsManager.getDoubleEscapeAction();
				if (action !== "none") {
					const now = Date.now();
					if (now - this.lastEscapeTime < 500) {
						if (action === "tree") {
							this.showTreeSelector();
						} else {
							this.showUserMessageSelector();
						}
						this.lastEscapeTime = 0;
					} else {
						this.lastEscapeTime = now;
					}
				}
			}
		};

		// Register app action handlers
		this.defaultEditor.onAction("app.clear", () => this.handleCtrlC());
		this.defaultEditor.onCtrlD = () => this.handleCtrlD();
		this.defaultEditor.onAction("app.suspend", () => this.handleCtrlZ());
		this.defaultEditor.onAction("app.thinking.cycle", () => this.cycleThinkingLevel());
		this.defaultEditor.onAction("app.model.cycleForward", () => this.cycleModel("forward"));
		this.defaultEditor.onAction("app.model.cycleBackward", () => this.cycleModel("backward"));

		// Global debug handler on TUI (works regardless of focus)
		this.ui.onDebug = () => this.handleDebugCommand();
		this.defaultEditor.onAction("app.model.select", () => this.showModelSelector());
		this.defaultEditor.onAction("app.tools.expand", () => this.toggleToolOutputExpansion());
		this.defaultEditor.onAction("app.thinking.toggle", () => this.toggleThinkingBlockVisibility());
		this.defaultEditor.onAction("app.editor.external", () => void this.handleOpenExternalEditor());
		this.defaultEditor.onAction(
			"app.message.copy",
			() => void this.handleCopyCommand({ flashConfirmation: true, preferSelection: true }),
		);
		this.defaultEditor.onAction("app.message.followUp", () => this.handleFollowUp());
		this.defaultEditor.onAction("app.message.dequeue", () => this.handleDequeue());
		this.defaultEditor.onAction("app.session.new", () => this.handleClearCommand());
		this.defaultEditor.onAction("app.session.tree", () => this.showTreeSelector());
		this.defaultEditor.onAction("app.session.fork", () => this.showUserMessageSelector());
		this.defaultEditor.onAction("app.session.resume", () => this.showSessionSelector());
		this.defaultEditor.onAction("app.session.toggleSidebar", () => this.toggleSessionSidebar());

		this.defaultEditor.onChange = (text: string) => {
			const wasBashMode = this.isBashMode;
			this.isBashMode = text.trimStart().startsWith("!");
			if (wasBashMode !== this.isBashMode) {
				this.updateEditorBorderColor();
			}
		};

		// Handle clipboard paste (triggered on Ctrl+V). Copied files use their original paths,
		// images are attached via temporary files, and plain text is the final fallback.
		this.defaultEditor.onPasteImage = () => {
			void this.handleClipboardPaste();
		};
	}

	private async handleRightClickPaste(): Promise<void> {
		const target = this.renderer.getFocusedComponent();
		const handleInput = target?.handleInput;
		if (!target || !handleInput) return;
		try {
			const text = await readClipboardText();
			if (!text || this.renderer.getFocusedComponent() !== target) return;
			handleInput.call(target, `\x1b[200~${text}\x1b[201~`);
			this.ui.requestRender();
		} catch {
			// Silently ignore clipboard errors (may not have permission, etc.)
		}
	}

	private async handleClipboardPaste(): Promise<void> {
		try {
			const filePaths = await readClipboardFilePaths();
			if (filePaths) {
				if (filePaths.some((filePath) => /\p{Cc}/u.test(filePath))) {
					throw new Error("Clipboard file path contains control characters");
				}
				const paths = this.isBashMode ? filePaths.map(quoteIfNeeded).join(" ") : filePaths.join("\n");
				const cursor = this.editor.getCursor?.();
				const currentLine = cursor ? (this.editor.getText().split("\n")[cursor.line] ?? "") : "";
				const characterBeforeCursor = cursor && cursor.col > 0 ? currentLine[cursor.col - 1] : "";
				const characterAfterCursor = cursor ? currentLine[cursor.col] : "";
				const leadingSpace = characterBeforeCursor && !/\s/.test(characterBeforeCursor) ? " " : "";
				const trailingSpace = characterAfterCursor && !/\s/.test(characterAfterCursor) ? " " : "";
				this.editor.insertTextAtCursor?.(`${leadingSpace}${paths}${trailingSpace}`);
				this.ui.requestRender();
				return;
			}

			const image = await readClipboardImage();
			if (image) {
				const tmpDir = os.tmpdir();
				const ext = extensionForImageMimeType(image.mimeType) ?? "png";
				const fileName = `pi-clipboard-${crypto.randomUUID()}.${ext}`;
				const filePath = path.join(tmpDir, fileName);
				fs.writeFileSync(filePath, Buffer.from(image.bytes));

				this.editor.insertTextAtCursor?.(filePath);
				this.ui.requestRender();
				return;
			}

			const text = await readClipboardText();
			if (text) {
				this.editor.insertTextAtCursor?.(text);
				this.ui.requestRender();
			}
		} catch (error) {
			this.showError(t("error.pasteFailed", { error: error instanceof Error ? error.message : String(error) }));
		}
	}

	private handleStartupSubmit(text: string): void {
		this.editor.setText(text);
		this.showStatus(t("status.startupInProgress"));
	}

	/**
	 * The read-only child transcript replaces the input frame instead of sitting above it: the whole
	 * frame (border, title, editor slot, status line, footer) is not rendered while it owns the pane,
	 * so it takes those rows. The pending-decision view keeps the frame — the main editor stays in
	 * the editor slot as the interjection surface. Dialogs and selectors borrow the editor slot, so
	 * the frame comes back whenever an installed one is visible.
	 */
	private isInputFrameVisible(): boolean {
		if (!this.agentView) return true;
		// A dialog parked under the child transcript is unrendered, so the frame stays hidden too.
		return this.activeSelectorToken !== undefined;
	}

	/** Top dialog when it is a confirmation that shares the input slot with the editor. */
	private coexistingConfirmDialog(): (typeof this.extensionDialogs)[number] | undefined {
		const top = this.extensionDialogs.at(-1);
		if (top?.coexist !== true || !this.editorContainer.children.includes(top.component)) return undefined;
		// An entry left in the stack while the slot was replaced by a pending view or an editor swap is
		// not a visible confirmation: showTopExtensionDialog's agentView/pendingView branch goes through
		// restoreEditorSlot -> showAgentViewSlot, which only installs the editor.
		return top;
	}

	/** Whether the input pane may move focus into the editor, given the open views and dialogs. */
	private canFocusEditor(): boolean {
		if (this.agentView || this.activeSelectorToken) return false;
		if (this.pendingView !== undefined) return true;
		const top = this.extensionDialogs.at(-1);
		return top === undefined || top.coexist === true;
	}

	/**
	 * The input area's focus target: its nearest focusable ancestor, the InputPane wrapping the
	 * editor slot. Falls back to the slot itself when the pane is not mounted.
	 */
	private inputAreaFocusTarget(): Component {
		return this.inputPane ?? this.editorContainer;
	}

	private isInputAreaFocused(): boolean {
		const focused = this.ui.getFocusedComponent();
		return focused === this.editor || focused === this.inputAreaFocusTarget();
	}

	/**
	 * Cross-pane keys: the focus traversal shortcuts and transcript search. Panes own everything else,
	 * so nothing here compares or names a pane.
	 */
	private handleFocusInput(data: string): { consume?: boolean; data?: string } | undefined {
		if (data === "\x1b[O") {
			this.terminalFocused = false;
			return { consume: true };
		}
		if (data === "\x1b[I") {
			this.terminalFocused = true;
			return { consume: true };
		}
		if (isKeyRelease(data)) return undefined;
		if (this.handleSearchInput(data)) return { consume: true };

		const next = this.keybindings.matches(data, "app.focus.next");
		const previous = this.keybindings.matches(data, "app.focus.previous");
		if (!next && !previous) return undefined;
		// Selectors, dialogs, and overlays own the keyboard while they are open. A confirmation that
		// shares the input slot with the editor is traversable, so it does not block the shortcuts.
		if (
			(this.extensionDialogs.length > 0 && !this.coexistingConfirmDialog()) ||
			this.activeSelectorToken ||
			this.ui.hasOverlay()
		)
			return undefined;
		const confirm = this.extensionDialogs.length > 0 ? this.coexistingConfirmDialog() : undefined;
		if (confirm) {
			if (next && this.isInputAreaFocused()) {
				this.ui.setFocus(confirm.component);
				return { consume: true };
			}
			if (previous && this.ui.getFocusedComponent() === confirm.component) {
				this.ui.setFocus(this.editor);
				return { consume: true };
			}
		}
		if (next) this.ui.focusNext();
		else this.ui.focusPrevious();
		return { consume: true };
	}

	private isTerminalWindowFocused(): boolean {
		return this.ui instanceof TuiAltScreen ? this.ui.isTerminalFocused : this.terminalFocused;
	}

	/**
	 * Escape outside the editor (sidebar, conversation pane) interrupts the root session's running
	 * turn, if there is one. It never cancels a sub agent; the sidebar's cancel-agent key does that.
	 */
	private cancelRunningTurn(): void {
		if (this.session.isStreaming) {
			this.restoreQueuedMessagesToEditor({ abort: true });
		} else if (this.session.isBashRunning) {
			this.session.abortBash();
		}
	}

	/** Cancel one child without touching the root run or its siblings. */
	private cancelOrchestratorAgent(taskId: string): void {
		const orchestrator = this.runtimeHost.orchestrator;
		if (orchestrator) {
			void orchestrator.scheduler
				.cancel(taskId)
				.catch((error: unknown) => this.showError(error instanceof Error ? error.message : String(error)));
			return;
		}
		const host = this.runtimeHost.subagentHost;
		if (!host) return;
		void host.stop(taskId).then(
			() => this.orchestratorPanel?.refresh(),
			(error: unknown) => this.showError(error instanceof Error ? error.message : String(error)),
		);
	}

	/**
	 * Search owns its keys while its overlay is open; the toggle opens it from anywhere. The overlay
	 * window itself (placement, focus, key routing to the focused box) belongs to the TUI.
	 */
	private handleSearchInput(data: string): boolean {
		const search = this.chatSearch;
		if (!search) return false;
		if (search.isOpen) {
			if (this.keybindings.matches(data, "tui.altScreen.searchNext")) {
				search.navigate(1);
				this.ui.requestRender();
				return true;
			}
			if (this.keybindings.matches(data, "tui.altScreen.searchPrevious")) {
				search.navigate(-1);
				this.ui.requestRender();
				return true;
			}
			if (this.keybindings.matches(data, "tui.altScreen.searchClose")) {
				this.closeTranscriptSearch();
				return true;
			}
			if (this.keybindings.matches(data, "tui.altScreen.search")) {
				this.closeTranscriptSearch();
				return true;
			}
			return false;
		}
		if (!this.keybindings.matches(data, "tui.altScreen.search")) return false;
		this.openTranscriptSearch();
		return true;
	}

	/** Open the pane's search box in a host-owned overlay at the terminal's top-right. */
	private openTranscriptSearch(): void {
		const search = this.chatSearch;
		if (!search || search.isOpen || this.ui.mode !== "fullscreen") return;
		search.open();
		this.chatSearchOverlay = this.ui.showOverlay(search.component, {
			anchor: "top-right",
			width: "40%",
			minWidth: 32,
			margin: 1,
			passViewportKeys: true,
		});
		this.ui.requestRender();
	}

	/** Hide the search overlay and drop its selection. */
	private closeTranscriptSearch(): void {
		const overlay = this.chatSearchOverlay;
		this.chatSearchOverlay = undefined;
		overlay?.hide();
		this.chatSearch?.close();
		this.ui.requestRender();
	}

	/**
	 * Focus identity of the conversation pane. The pane represents the document it shows, including
	 * the read-only child transcript, so clicks, focus traversal, and the frame's focus tint all
	 * land on the same component.
	 */
	private conversationFocusTarget(): Component | undefined {
		return this.transcriptScrollView ?? this.agentView?.view;
	}

	/** The panel shows when the user has not dismissed it and the terminal is wide enough for both panes. */
	private isSidebarVisible(): boolean {
		return this.sidebarEnabled && this.ui.terminal.columns >= this.sidebarMinTerminalWidth;
	}

	/** A hidden panel cannot keep keyboard focus, so hand it back to the editor. */
	private syncSidebarFocus(): void {
		if (this.isSidebarVisible()) return;
		// The panel's own focus state says whether focus has to move; no identity comparison.
		if (this.orchestratorPanel?.focused !== true) return;
		this.ui.setFocus(this.conversationFocusTarget() ?? this.editor);
	}

	/** Toggle the orchestration panel, or fall back to the full session selector on narrow terminals. */
	private toggleSessionSidebar(): void {
		if (this.ui.terminal.columns < this.sidebarMinTerminalWidth) {
			this.showSessionSelector();
			return;
		}
		const panel = this.orchestratorPanel;
		if (!panel) return;
		// A dialog owns the keyboard until it is answered or dismissed; the toggle only changes the
		// layout, so the answer field keeps focus and its text.
		if (this.extensionDialogs.length > 0) {
			this.sidebarEnabled = !this.sidebarEnabled;
			panel.refresh();
			this.ui.requestRender();
			return;
		}
		if (panel.focused) {
			this.sidebarEnabled = false;
		} else {
			this.sidebarEnabled = true;
			panel.refresh();
			this.ui.setFocus(panel);
		}
		this.syncSidebarFocus();
		this.ui.requestRender();
	}

	/** Rebind panel listeners after the runtime swaps its orchestrator. */
	private bindOrchestratorPanel(): void {
		for (const unsubscribe of this.orchestratorPanelUnsubscribes.splice(0)) unsubscribe();
		this.orchestratorPanelHostUnsubscribe?.();
		this.orchestratorPanelHostUnsubscribe = undefined;
		const orchestrator = this.runtimeHost.orchestrator;
		const refresh = () => this.scheduleOrchestratorPanelRefresh();
		// The plain host emits the same session events as the orchestrator's; one mapping serves both.
		const subscribeHost = (host: SessionHost): (() => void) =>
			host.subscribe((event) => {
				if (
					event.type === "session_event" &&
					this.agentView?.sessionId === event.sessionId &&
					event.event.type === "message_end"
				) {
					this.refreshAgentView();
				}
				if (event.type === "session_state") {
					refresh();
					return;
				}
				if (event.type !== "session_event") return;
				const type = event.event.type;
				if (type === "entry_appended") {
					const entry = event.event.entry;
					if (
						entry.type === "message" &&
						entry.message.role === "toolResult" &&
						entry.message.toolName.startsWith("orchestrator_")
					) {
						this.schedulePendingViewRefresh();
					}
				}
				if (
					type === "agent_start" ||
					type === "message_end" ||
					type === "entry_appended" ||
					type === "agent_end" ||
					type === "agent_settled"
				) {
					refresh();
				}
			});
		const host = orchestrator?.scheduler.host ?? this.runtimeHost.subagentHost;
		if (host) this.orchestratorPanelHostUnsubscribe = subscribeHost(host);
		// Activity lines name worktrees for humans; the internal ids never reach the transcript.
		setWorktreeNameResolver(orchestrator ? (id) => orchestrator.worktreeName?.(id) : undefined);
		this.attentionTracker.reset();
		if (!orchestrator) {
			this.orchestratorPanel?.setWorktreeProvider(undefined, undefined);
			return;
		}
		const worktrees = this.orchestratorWorktreeControls();
		// Render from the status cache so binding never waits for a git status spawn.
		this.orchestratorPanel?.setWorktreeProvider(
			worktrees ? () => this.orchestratorWorktreeControls()?.listCached() ?? Promise.resolve([]) : undefined,
			worktrees ? (id) => this.orchestratorWorktreeControls()?.isInUse(id) ?? true : undefined,
		);
		if (worktrees) void this.refreshWorktreeStatusesOnce(worktrees);
		// The watchdog's tier-3 item is a pending item like any other: the attention rule notifies it
		// once and retracts it; a change only needs the window redrawn.
		const unsubscribePending = orchestrator.subscribePendingChanges?.(() => {
			this.schedulePendingViewRefresh();
			refresh();
		});
		if (unsubscribePending) this.orchestratorPanelUnsubscribes.push(unsubscribePending);
		this.orchestratorPanelUnsubscribes.push(
			orchestrator.scheduler.subscribe((event) => {
				if (event.type === "task") {
					this.schedulePendingViewRefresh();
					refresh();
				}
			}),
		);
	}

	/** Coalesce bursts of host events before the sidebar rescans task and session state. */
	private scheduleOrchestratorPanelRefresh(): void {
		if (this.orchestratorPanelRefreshTimer) return;
		this.orchestratorPanelRefreshTimer = setTimeout(() => {
			this.orchestratorPanelRefreshTimer = undefined;
			this.orchestratorPanel?.refresh();
		}, 30);
		this.orchestratorPanelRefreshTimer.unref();
	}

	/** Coalesce pending-item changes before regrouping the conversation history. */
	private schedulePendingViewRefresh(): void {
		if (!this.pendingView || this.pendingViewRefreshTimer) return;
		this.pendingViewRefreshTimer = setTimeout(() => {
			this.pendingViewRefreshTimer = undefined;
			this.pendingView?.refresh();
		}, 30);
		this.pendingViewRefreshTimer.unref();
	}

	private orchestratorWorktreeControls(): OrchestratorPanelWorktreeControls | undefined {
		return this.runtimeHost.orchestrator?.worktrees;
	}

	/**
	 * The cached list warms worktree statuses in the background. Re-render once that warm-up settles so
	 * dirty markers appear, without turning the panel's own refresh into a status polling loop.
	 */
	private async refreshWorktreeStatusesOnce(controls: OrchestratorPanelWorktreeControls): Promise<void> {
		try {
			await controls.refreshStatuses();
		} catch {
			// The cache warm-up is best-effort; the accurate list() surfaces status errors.
			return;
		}
		this.orchestratorPanel?.refreshWorktreesNow();
	}

	private async createWorktreeFromPanel(): Promise<void> {
		const controls = this.orchestratorWorktreeControls();
		if (!controls) return;
		const name = await this.showExtensionInput(
			t("orchestrator.worktree.createTitle"),
			t("orchestrator.worktree.createPlaceholder"),
		);
		const trimmedName = name?.trim();
		if (!trimmedName) return;
		try {
			const worktree = await controls.create({ name: trimmedName });
			this.showStatus(
				t("orchestrator.worktree.created", { name: worktree.name, branch: worktree.branch ?? "detached" }),
			);
			this.orchestratorPanel?.refreshWorktreesNow();
		} catch (error: unknown) {
			this.showError(error instanceof Error ? error.message : String(error));
		}
	}

	private async integrateWorktreeFromPanel(sourceId: string): Promise<void> {
		const controls = this.orchestratorWorktreeControls();
		if (!controls) return;
		try {
			const worktrees = await controls.list();
			const source = worktrees.find((worktree) => worktree.id === sourceId);
			if (!source) throw new Error(t("orchestrator.worktree.missing"));
			this.assertWorktreeMutationAllowed(source, controls, "integrate");
			const sourceName = source.primary ? t("orchestrator.worktree.root") : source.name;
			const targets = worktrees.filter(
				(worktree) =>
					worktree.id !== source.id &&
					worktree.branch !== undefined &&
					!worktree.dirty &&
					!controls.isInUse(worktree.id),
			);
			if (targets.length === 0) throw new Error(t("orchestrator.worktree.noIntegrateTargets"));
			const labels = targets.map(
				(target) =>
					`${target.primary ? t("orchestrator.worktree.root") : target.name} · ${target.branch} [${target.id}]`,
			);
			const selected = await this.showExtensionSelector(t("orchestrator.worktree.integrateTitle"), labels);
			if (!selected) return;
			const target = targets[labels.indexOf(selected)];
			if (!target) return;
			const targetName = target.primary ? t("orchestrator.worktree.root") : target.name;
			const confirmed = await this.showExtensionConfirm(
				t("orchestrator.worktree.integrateConfirmTitle"),
				t("orchestrator.worktree.integrateConfirm", {
					target: targetName,
					targetBranch: target.branch ?? "detached",
					source: sourceName,
					sourceBranch: source.branch ?? "detached",
				}),
			);
			if (!confirmed) return;
			const latest = await controls.list();
			const latestSource = latest.find((worktree) => worktree.id === source.id);
			const latestTarget = latest.find((worktree) => worktree.id === target.id);
			if (!latestSource || !latestTarget) throw new Error(t("orchestrator.worktree.missing"));
			this.assertWorktreeMutationAllowed(latestSource, controls, "integrate");
			this.assertWorktreeMutationAllowed(latestTarget, controls, "integrate");
			const result = await controls.integrate(source.id, target.id);
			if (result.state === "conflict") {
				this.showError(result.message);
			} else if (result.state === "already_integrated") {
				this.showStatus(t("orchestrator.worktree.alreadyIntegrated", { source: sourceName, target: targetName }));
			} else {
				this.showStatus(t("orchestrator.worktree.integrated", { source: sourceName, target: targetName }));
			}
			this.orchestratorPanel?.refreshWorktreesNow();
		} catch (error: unknown) {
			this.showError(error instanceof Error ? error.message : String(error));
		}
	}

	private async removeWorktreeFromPanel(worktreeId: string): Promise<void> {
		const controls = this.orchestratorWorktreeControls();
		if (!controls) return;
		try {
			const worktree = (await controls.list()).find((candidate) => candidate.id === worktreeId);
			if (!worktree) throw new Error(t("orchestrator.worktree.missing"));
			this.assertWorktreeMutationAllowed(worktree, controls, "remove");
			const confirmed = await this.showExtensionConfirm(
				t("orchestrator.worktree.removeTitle"),
				t("orchestrator.worktree.removeConfirm", {
					name: worktree.name,
					branch: worktree.branch ?? "detached",
					path: worktree.path,
				}),
			);
			if (!confirmed) return;
			const latest = (await controls.list()).find((candidate) => candidate.id === worktreeId);
			if (!latest) throw new Error(t("orchestrator.worktree.missing"));
			this.assertWorktreeMutationAllowed(latest, controls, "remove");
			await controls.remove(worktreeId);
			this.showStatus(t("orchestrator.worktree.removed", { name: worktree.name }));
			this.orchestratorPanel?.refreshWorktreesNow();
		} catch (error: unknown) {
			this.showError(error instanceof Error ? error.message : String(error));
		}
	}

	private assertWorktreeMutationAllowed(
		worktree: { id: string; primary: boolean; branch?: string; dirty: boolean; changedFiles: number },
		controls: OrchestratorPanelWorktreeControls,
		action: "integrate" | "remove",
	): void {
		if (action === "remove" && worktree.primary) throw new Error(t("orchestrator.worktree.cannotRemoveRoot"));
		if (controls.isInUse(worktree.id)) throw new Error(t("orchestrator.worktree.inUse"));
		if (worktree.dirty) throw new Error(t("orchestrator.worktree.dirty", { count: worktree.changedFiles }));
		if (action === "integrate" && !worktree.branch) throw new Error(t("orchestrator.worktree.detached"));
	}

	/** Read task state and each child's todo list only when an event asks for a refresh. */
	private collectOrchestratorAgents(): OrchestratorPanelAgent[] {
		const orchestrator = this.runtimeHost.orchestrator;
		if (!orchestrator) {
			const host = this.runtimeHost.subagentHost;
			if (!host) return [];
			// Without orchestration the plain host's children are the only rows: no assignment, agent id
			// or worktree stands behind them, so their session is both the row identity and its label.
			return host
				.list(this.sessionManager.getSessionId())
				.filter((child) => !child.closed)
				.map((child) => InteractiveMode.prototype.plainChildRow.call(this, host, child));
		}
		const deleted = orchestrator.deletedAgents();
		// A deleted sub agent leaves the sidebar; its assignment stays on record for the ledger.
		const assignments = orchestrator.scheduler.list().filter((task) => !task.agentId || !deleted.has(task.agentId));
		return assignments.map((task) => {
			const session = findTaskSession(orchestrator, task.id, task.agentId);
			return {
				taskId: task.id,
				...(task.agentId ? { agentId: task.agentId } : {}),
				worktreeId: task.worktreeId ?? task.request.worktreeId ?? "root",
				role: task.request.role,
				task: task.request.task,
				status: task.status,
				reviewOutcome: task.reviewOutcome,
				todos: session ? this.todosForSession(session.sessionManager) : [],
			};
		});
	}

	/** One row for a plain host child; its label falls back to the session id when anything is unreadable. */
	private plainChildRow(host: SessionHost, child: HostedSessionInfo): OrchestratorPanelAgent {
		let label = child.id;
		let todos: TodoItem[] = [];
		try {
			const manager = host.session(child.id).sessionManager;
			label = sessionLabel(manager, child.id);
			todos = this.todosForSession(manager);
		} catch {
			// A child that closed between list() and here keeps its row under its session id.
			label = child.id;
			todos = [];
		}
		return {
			taskId: child.id,
			role: "worker",
			task: label,
			status: plainChildStatus(child),
			todos,
		};
	}

	/** Reuse the last todo projection until this session appends or switches a branch. */
	private todosForSession(manager: SessionManager): TodoItem[] {
		const version = manager.getBranchVersion();
		const cached = this.todoSnapshotCache.get(manager);
		if (cached?.version === version) return cached.todos;
		const todos = latestTodos(manager.getBranch());
		this.todoSnapshotCache.set(manager, { version, todos });
		return todos;
	}

	/** Delete the selected node; the orchestrator enforces the completion and worktree guards. */
	private async deleteOrchestrationNode(target: {
		taskId?: string;
		worktreeId?: string;
		assignmentId?: string;
	}): Promise<void> {
		const orchestrator = this.runtimeHost.orchestrator;
		if (!orchestrator) {
			const host = this.runtimeHost.subagentHost;
			const id = target.assignmentId ?? target.taskId;
			if (!host || !id) return;
			try {
				await host.delete(id);
				this.scheduleOrchestratorPanelRefresh();
			} catch (error) {
				this.showError(error instanceof Error ? error.message : String(error));
			}
			return;
		}
		try {
			if (target.taskId) await orchestrator.deleteNode({ taskId: target.taskId });
			else if (target.worktreeId) await orchestrator.deleteNode({ worktreeId: target.worktreeId });
			else if (target.assignmentId) await orchestrator.deleteNode({ assignmentId: target.assignmentId });
			// Deleting a task or worktree removes worktrees behind the agent/task rows, so the
			// worktree list must re-pull as well; refresh() alone only re-renders those rows.
			this.orchestratorPanel?.refreshWorktreesNow();
			this.orchestratorPanel?.refresh();
		} catch (error) {
			this.showError(error instanceof Error ? error.message : String(error));
		}
	}

	/**
	 * Task trees with what each task row shows: elapsed duration and attempt count, plus whether the
	 * lead or a subtask is working.
	 */
	private orchestratorTaskRows(): OrchestratorPanelTask[] {
		const orchestrator = this.runtimeHost.orchestrator;
		const trees = orchestrator?.taskTrees?.() ?? [];
		if (!orchestrator) return trees;
		const working = new Set(
			(orchestrator.taskStates?.() ?? []).filter((state) => state.working).map((state) => state.taskId),
		);
		const now = Date.now();
		// A task whose duration is above the threshold renders its label red; the threshold is a
		// setting because "over the threshold" stays the user's call, not a hard limit.
		const orchestration = this.settingsManager.getSettings().orchestration;
		const redMinutes = orchestration?.costRedMinutes ?? 120;
		return trees.map((tree) => {
			let attempts = 0;
			for (const worktree of tree.worktrees) {
				for (const subtask of worktree.subtasks) attempts += subtask.attempt ?? 1;
			}
			const durationMs = (tree.endedAt ?? now) - tree.startedAt;
			return {
				...tree,
				working: working.has(tree.taskId),
				cost: {
					attempts,
					durationMs,
					...(durationMs >= redMinutes * 60_000 ? { over: true } : {}),
				},
			};
		});
	}

	/**
	 * Session-level sidebar state, pulled on every panel refresh: the root's own running state, the
	 * tasks that need the user, and the stuck facts. It also keeps the human-attention side effects
	 * in step: a desktop notification the first time a task's notice appears, the terminal's blocked
	 * indicator while any notice is up, and the open pending view.
	 */
	private syncOrchestrationStatus(): OrchestratorPanelStatus {
		const rootRunning = this.session.isStreaming;
		const orchestrator = this.runtimeHost.orchestrator;
		if (!orchestrator) {
			this.programStatus.setBlocked("orchestration-attention", undefined);
			return { rootRunning, attention: 0, health: [] };
		}
		const titles = new Map((orchestrator.taskTrees?.() ?? []).map((task) => [task.taskId, task.title]));
		const notices = attentionNotices(
			(orchestrator.pendingItems?.() ?? []).map(({ item }) => item),
			orchestrator.taskStates?.() ?? [],
		);
		for (const notice of this.attentionTracker.update(notices)) {
			const task = notice.taskId
				? (titles.get(notice.taskId) ?? t("orchestrator.pending.untitled"))
				: t("orchestrator.pending.crossTask");
			this.notifyHuman(
				t("orchestrator.notify.title"),
				t("orchestrator.notify.body", { task, what: notice.blocksWhat.join(" · ") }),
			);
		}
		this.programStatus.setBlocked(
			"orchestration-attention",
			notices.length > 0
				? { kind: "question", message: t("orchestrator.attention.status", { count: notices.length }) }
				: undefined,
		);
		const now = Date.now();
		const health: OrchestratorPanelHealth[] = [];
		for (const fact of orchestrator.healthFacts?.() ?? []) {
			// The sidebar only answers "is something stuck, and where"; pending and leak facts stay in
			// the status command.
			if (fact.kind !== "dead" && fact.kind !== "retry" && fact.kind !== "silent" && fact.kind !== "integration") {
				continue;
			}
			const where =
				(fact.taskId ? titles.get(fact.taskId) : undefined) ??
				(/^wt-[\da-f]{8}$/i.test(fact.subject) ? worktreeDisplayName(fact.subject) : fact.subject);
			health.push({ kind: fact.kind, where, elapsedMs: Math.max(0, now - fact.since) });
		}
		return { rootRunning, attention: notices.length, health };
	}

	/** One desktop notification for something that needs the user, under the user's notification mode. */
	private notifyHuman(title: string, message: string): void {
		notifyDesktop(
			{ title, message },
			this.settingsManager.getTaskCompletionNotificationMode(),
			!this.isTerminalWindowFocused(),
		);
	}

	/**
	 * Show the pending-decision view in the conversation pane. It is a view of its own, like the
	 * read-only transcript: the root keeps running, answers never pass through the root chat, and the
	 * view's state lives in {@link pendingWindowState}, so leaving and coming back loses nothing. The
	 * main editor stays in the editor slot: its Enter interjects to the root and closes the view.
	 */
	private openPendingView(): void {
		// A selector owns the slot and focus; taking it now would strand that UI. A parked extension
		// dialog does not: it is refocused when the user returns to the root chat.
		if (this.activeSelectorToken) {
			this.showStatus(t("orchestrator.agentView.busy"));
			return;
		}
		this.closeAgentView();
		const view = createPendingWindow({
			tui: this.ui,
			theme,
			state: this.pendingWindowState,
			load: () => this.pendingWindowTasks(),
			viewportHeight: () => this.transcriptScrollView?.viewportHeight ?? 0,
			onAnswer: (question, answer) => this.answerPendingFromView(question, answer),
			onFocusEditor: () => this.ui.setFocus(this.editor),
			onClose: () => this.closePendingView(),
		});
		this.pendingView = view;
		view.focused = true;
		this.transcriptScrollView?.selection.clear();
		this.transcriptHost.show(view);
		this.showAgentViewSlot();
		view.refresh();
		this.ui.requestRender();
	}

	private closePendingView(): void {
		const view = this.pendingView;
		if (!view) return;
		view.focused = false;
		this.pendingView = undefined;
		this.transcriptScrollView?.selection.clear();
		this.transcriptHost.show(this.chatContainer);
		this.restoreEditorSlot();
		this.orchestratorPanel?.refresh();
	}

	/** Open questions and answered history, grouped per task, for the pending view. */
	private pendingWindowTasks(): PendingWindowTask[] {
		const orchestrator = this.runtimeHost.orchestrator;
		if (!orchestrator) return [];
		const titles = new Map((orchestrator.taskTrees?.() ?? []).map((task) => [task.taskId, task.title]));
		return groupPendingDecisions(
			(orchestrator.pendingItems?.() ?? []).map(({ item }) => item),
			orchestrator.answeredPending?.() ?? [],
			titles,
			this.pendingWindowState.selectedKey,
		);
	}

	/** Deliver one answer to the item it answers, right away; the lead gets it from the orchestrator. */
	private async answerPendingFromView(question: PendingWindowQuestion, answer: string): Promise<boolean> {
		const orchestrator = this.runtimeHost.orchestrator;
		if (!orchestrator?.answerPending) return false;
		try {
			await orchestrator.answerPending(question.id, answer);
		} catch (error) {
			this.showError(error instanceof Error ? error.message : String(error));
			return false;
		}
		this.orchestratorPanel?.refresh();
		return true;
	}

	/** Resolve the row's live child session; deleted and closed children have none. */
	private resolveAgentSession(id: string): AgentSession | undefined {
		const orchestrator = this.runtimeHost.orchestrator;
		if (orchestrator) return findTaskSession(orchestrator, id);
		const host = this.runtimeHost.subagentHost;
		if (!host) return undefined;
		try {
			return host.session(id);
		} catch {
			return undefined;
		}
	}

	/**
	 * Footer metrics follow the conversation the user is looking at: the open read-only child view
	 * when there is one, and the root session otherwise. Selecting a panel row does not change this.
	 */
	private currentSessionMetrics(): OrchestratorPanelMetrics | undefined {
		const session = this.agentView
			? InteractiveMode.prototype.resolveAgentSession.call(this, this.agentView.taskId)
			: this.session;
		if (!session) return undefined;
		const metrics = session.getRequestMetrics();
		const contextPercent = metrics?.contextPercent ?? session.getContextUsage()?.percent ?? undefined;
		const version = session.sessionManager.getBranchVersion();
		if (version !== this._cacheHitRateVersion) {
			this._cacheHitRate = computeCacheHitRate(session.getSessionStats().tokens);
			this._cacheHitRateVersion = version;
		}
		return {
			ttftMs: metrics?.ttftMs,
			contextPercent,
			tokensPerSecond: metrics?.tokensPerSecond,
			cacheHitRate: this._cacheHitRate,
		};
	}

	/** Install a component into the editor slot and give it focus. */
	private setEditorSlot(
		component: Component,
		focus: Component = component,
		options: { keepEditor?: boolean } = {},
	): void {
		this.editorContainer.clear();
		// Keep the editor first: PromptInput.getText() reads children[0] as the editor.
		if (options.keepEditor && component !== this.editor) this.editorContainer.addChild(this.editor);
		this.editorContainer.addChild(component);
		this.ui.setFocus(focus);
		this.ui.requestRender();
	}

	/**
	 * Reinstall the editor slot after a dialog, selector, or reload box closes. A dialog that parked
	 * while a child-transcript or pending view was open is installed and focused here, so returning
	 * to the root chat puts the keyboard straight back on the waiting question.
	 */
	private restoreEditorSlot(editor: Component = this.editor as Component): void {
		if (this.agentView || this.pendingView) {
			this.showAgentViewSlot();
			return;
		}
		// A dialog owns the editor slot; restoring the editor here would hide it while its promise
		// stays pending, which leaves the UI waiting for an answer it can no longer show.
		const top = this.extensionDialogs.at(-1);
		if (top) {
			this.setEditorSlot(top.component, top.component, { keepEditor: top.coexist === true });
			this.programStatus.setBlocked("extension-dialog", top.blocked);
			return;
		}
		this.setEditorSlot(editor);
	}

	/** Show the read-only transcript or the pending view full-pane and keep the keyboard on it. */
	private showAgentViewSlot(): void {
		const active = this.agentView?.view ?? this.pendingView;
		if (!active) {
			this.setEditorSlot(this.editor as Component);
			return;
		}
		if (this.agentView) {
			// The read-only view hides the whole input frame, so the slot stays empty: no submittable
			// editor can sit behind the view while it owns the keyboard.
			this.editorContainer.clear();
			this.ui.setFocus(this.conversationFocusTarget() ?? active);
			this.ui.requestRender();
			return;
		}
		// The pending view keeps the frame: the main editor stays in the slot as the interjection
		// surface. Enter on it sends to the root and closes the view, so the keyboard follows the
		// view's own focus between the pane and the editor.
		this.setEditorSlot(this.editor as Component, this.conversationFocusTarget() ?? active);
	}

	/** Open a child session as a read-only transcript; the live chat stays intact off-screen. */
	private openAgentView(taskId: string): void {
		// A selector owns the slot and focus; taking it now would strand that UI. A parked extension
		// dialog does not: it is refocused when the user returns to the root chat.
		if (this.activeSelectorToken) {
			this.showStatus(t("orchestrator.agentView.busy"));
			return;
		}
		if (this.pendingView) this.closePendingView();
		const view = new AgentTranscriptView();
		view.onBack = () => this.closeAgentView();
		this.agentView = { taskId, view };
		this.transcriptScrollView?.selection.clear();
		this.transcriptHost.show(view);
		this.showAgentViewSlot();
		this.refreshAgentView();
		// The footer now describes the child session, so pull metrics once for the switch.
		this.orchestratorPanel?.refresh();
		this.ui.requestRender();
	}

	private closeAgentView(): void {
		if (!this.agentView) return;
		this.agentView = undefined;
		this.transcriptScrollView?.selection.clear();
		this.transcriptHost.show(this.chatContainer);
		this.restoreEditorSlot();
		// Back on the root conversation, so the footer follows the root session again.
		this.orchestratorPanel?.refresh();
	}

	/**
	 * Panel entry that leaves a read-only child transcript or the pending view. Closing either
	 * restores the editor slot and gives the keyboard back to the main conversation; without an open
	 * view it does nothing.
	 */
	private openMainSession(): void {
		this.closeAgentView();
		if (this.pendingView) this.closePendingView();
	}

	/** Re-read only the selected child session, so unrelated orchestration events never rebuild it. */
	private refreshAgentView(): void {
		const active = this.agentView;
		if (!active) return;
		// Narrow the row id once; re-reading this.agentView would lose the guard's narrowing.
		const taskId = active.taskId;
		const orchestrator = this.runtimeHost.orchestrator;
		const task = orchestrator?.scheduler.list().find((item) => item.id === taskId);
		const session = InteractiveMode.prototype.resolveAgentSession.call(this, taskId);
		// A live plain child reads its own manager; a closed one reads the parent's persisted
		// HOST_CHILD reference, and orchestrated tasks keep their existing transcript lookup.
		const transcriptManager = orchestrator
			? findTaskTranscriptManager(orchestrator, taskId, this.sessionManager, task?.agentId)
			: session
				? session.sessionManager
				: findPersistedChildTranscript(this.sessionManager, task?.agentId ?? taskId);
		let messages: AgentMessage[] = [];
		if (transcriptManager) {
			try {
				messages = transcriptManager.buildSessionProjection().messages;
			} catch {
				messages = [];
			}
		}
		active.sessionId = session?.sessionId ?? transcriptManager?.getSessionId();
		const row = InteractiveMode.prototype.collectOrchestratorAgents.call(this).find((item) => item.taskId === taskId);
		let agent: OrchestratorPanelAgent;
		if (row) {
			agent = row;
		} else {
			// A deleted or closed child has no live row. A deleted task keeps the assignment text and the
			// recorded status it had before deletion; a closed plain child is named from its manager.
			const manager = session?.sessionManager ?? transcriptManager;
			let label = task?.request.task ?? taskId;
			if (!task && manager) {
				try {
					label = sessionLabel(manager, taskId);
				} catch {
					label = taskId;
				}
			}
			const host = this.runtimeHost.subagentHost;
			let child: HostedSessionInfo | undefined;
			if (host) {
				try {
					child = host.inspect(taskId);
				} catch {
					child = undefined;
				}
			}
			agent = {
				taskId,
				role: "worker",
				task: label,
				status: task?.status ?? (child ? plainChildStatus(child) : "created"),
				todos: [],
			};
		}
		const plan = planAgentTranscript({
			agent,
			// `missing` wins whenever neither a live session nor projected messages exist; persisted
			// messages keep a closed child readable.
			sessionAvailable: session !== undefined || messages.length > 0,
			messages,
		});
		const cwd = transcriptManager?.getCwd() ?? this.sessionManager.getCwd();
		active.view.setContent(plan, (target, bodyMessages) => this.renderAgentMessages(target, bodyMessages, cwd));
		this.ui.requestRender();
	}

	/** Render projected child messages with the same components as the live transcript, without side effects. */
	private renderAgentMessages(target: AgentTranscriptView, messages: readonly AgentMessage[], cwd: string): void {
		const pendingTools = new Map<string, ToolExecutionComponent>();
		for (const message of messages) {
			switch (message.role) {
				case "assistant": {
					const assistant = new AssistantMessageComponent(
						message,
						this.hideThinkingBlock,
						this.getMarkdownThemeWithSettings(),
						this.hiddenThinkingLabel,
						this.outputPad,
						this.getMarkdownTransformers(),
						undefined,
						undefined,
						this.showMessageBlock,
					);
					target.addChild(new Spacer(1));
					target.addChild(assistant);
					for (const content of message.content) {
						if (content.type !== "toolCall") continue;
						if (isHiddenOrchestrationTool(content.name)) continue;
						const component = new ToolExecutionComponent(
							content.name,
							content.id,
							content.arguments,
							{
								showImages: this.settingsManager.getShowImages(),
								imageWidthCells: this.settingsManager.getImageWidthCells(),
								outputPad: this.outputPad,
								compactActivity: isCompactOrchestrationTool(content.name),
							},
							this.getRegisteredToolDefinition(content.name),
							this.ui,
							cwd,
						);
						component.setExpanded(this.toolOutputExpanded);
						assistant.addTool(component);
						if (message.stopReason === "aborted" || message.stopReason === "error") {
							const errorMessage =
								message.stopReason === "aborted"
									? t("status.operationAborted")
									: message.errorMessage || t("error.error");
							component.updateResult({ content: [{ type: "text", text: errorMessage }], isError: true });
						} else {
							pendingTools.set(content.id, component);
						}
					}
					break;
				}
				case "toolResult": {
					const component = pendingTools.get(message.toolCallId);
					if (component) {
						component.updateResult(message);
						pendingTools.delete(message.toolCallId);
					}
					break;
				}
				case "bashExecution": {
					const component = new BashExecutionComponent(
						message.command,
						this.ui,
						message.excludeFromContext,
						this.outputPad,
					);
					if (message.output) component.appendOutput(message.output);
					component.setComplete(
						message.exitCode,
						message.cancelled,
						message.truncated ? ({ truncated: true } as TruncationResult) : undefined,
						message.fullOutputPath,
					);
					target.addChild(component);
					break;
				}
				case "custom": {
					if (!message.display || isHiddenOrchestrationMessage(message.customType)) break;
					if (isAgentMessage(message.customType)) {
						target.addChild(new Spacer(1));
						target.addChild(new ThemedText(() => theme.fg("muted", formatAgentMessageLine(message)), 1, 0));
						break;
					}
					const component = new CustomMessageComponent(
						message,
						this.session.extensionRunner.getMessageRenderer(message.customType),
						this.getMarkdownThemeWithSettings(),
						this.outputPad,
					);
					component.setExpanded(this.toolOutputExpanded);
					target.addChild(component);
					break;
				}
				case "compactionSummary": {
					target.addChild(new Spacer(1));
					const component = new CompactionSummaryMessageComponent(
						message,
						this.getMarkdownThemeWithSettings(),
						this.outputPad,
					);
					component.setExpanded(this.toolOutputExpanded);
					target.addChild(component);
					break;
				}
				case "branchSummary": {
					target.addChild(new Spacer(1));
					const component = new BranchSummaryMessageComponent(
						message,
						this.getMarkdownThemeWithSettings(),
						this.outputPad,
					);
					component.setExpanded(this.toolOutputExpanded);
					target.addChild(component);
					break;
				}
				case "user": {
					const textContent = this.getUserMessageText(message);
					if (!textContent) break;
					target.addChild(new Spacer(1));
					const skillBlock = parseSkillBlock(textContent);
					if (skillBlock) {
						const component = new SkillInvocationMessageComponent(
							skillBlock,
							this.getMarkdownThemeWithSettings(),
							this.outputPad,
						);
						component.setExpanded(this.toolOutputExpanded);
						target.addChild(component);
						if (skillBlock.userMessage) {
							target.addChild(new Spacer(1));
							target.addChild(
								new UserMessageComponent(
									skillBlock.userMessage,
									this.getMarkdownThemeWithSettings(),
									this.outputPad,
									this.getMarkdownTransformers(),
									undefined,
									undefined,
									this.messageTerminalColumns,
								),
							);
						}
					} else {
						target.addChild(
							new UserMessageComponent(
								textContent,
								this.getMarkdownThemeWithSettings(),
								this.outputPad,
								this.getMarkdownTransformers(),
								undefined,
								undefined,
								this.messageTerminalColumns,
							),
						);
					}
					break;
				}
				case "system":
					break;
				default: {
					const _exhaustive: never = message;
				}
			}
		}
	}

	private setupEditorSubmitHandler(): void {
		this.defaultEditor.onSubmit = async (text: string) => {
			text = text.trim();
			if (!text) return;
			// While the pending view is open the main editor is the interjection surface: the message
			// goes to the root conversation, and the view closes so the chat takes over the pane.
			if (this.pendingView) this.closePendingView();
			// Open selectors in the current prompt, without leaving the landing page.
			if (text === "/settings") {
				this.showSettingsSelector();
				this.editor.setText("");
				return;
			}
			if (text === "/scoped-models") {
				this.editor.setText("");
				await this.showModelsSelector();
				return;
			}
			if (text === "/model") {
				this.editor.setText("");
				this.showModelSelector();
				return;
			}
			if (text === "/thinking") {
				this.editor.setText("");
				this.showThinkingSelector();
				return;
			}
			if (text === "/trust") {
				this.showTrustSelector();
				this.editor.setText("");
				return;
			}
			if (text === "/resume") {
				this.showSessionSelector();
				this.editor.setText("");
				return;
			}

			// Commands that write to the transcript still need the conversation view.
			this.startConversation();
			if (text.startsWith("/model ")) {
				const searchTerm = text.slice(7).trim();
				this.editor.setText("");
				await this.handleModelCommand(searchTerm);
				return;
			}
			if (text.startsWith("/thinking ")) {
				const searchTerm = text.slice(10).trim();
				this.editor.setText("");
				this.handleThinkingCommand(searchTerm);
				return;
			}
			if (text === "/roles" || text.startsWith("/roles ")) {
				const rest = text === "/roles" ? "" : text.slice("/roles ".length).trim();
				this.editor.setText("");
				await this.handleRolesCommand(rest);
				return;
			}
			if (text === ORCHESTRATOR_COMMAND || text.startsWith(`${ORCHESTRATOR_COMMAND} `)) {
				const rest = text === ORCHESTRATOR_COMMAND ? "" : text.slice(ORCHESTRATOR_COMMAND.length + 1).trim();
				this.editor.setText("");
				this.handleOrchestratorCommand(rest);
				return;
			}
			if (text === "/export" || text.startsWith("/export ")) {
				await this.handleExportCommand(text);
				this.editor.setText("");
				return;
			}
			if (text === "/import" || text.startsWith("/import ")) {
				await this.handleImportCommand(text);
				this.editor.setText("");
				return;
			}
			if (text === "/share") {
				await this.handleShareCommand();
				this.editor.setText("");
				return;
			}
			if (text === "/bug" || text.startsWith("/bug ")) {
				const hint = text.slice("/bug".length).trim();
				this.editor.setText("");
				await this.handleBugCommand(hint ? hint : undefined);
				return;
			}
			if (text === "/copy") {
				await this.handleCopyCommand();
				this.editor.setText("");
				return;
			}
			if (text === "/name" || text.startsWith("/name ")) {
				this.handleNameCommand(text);
				this.editor.setText("");
				return;
			}
			if (text === "/session") {
				this.handleSessionCommand();
				this.editor.setText("");
				return;
			}
			if (text === "/changelog") {
				this.handleChangelogCommand();
				this.editor.setText("");
				return;
			}
			if (text === "/hotkeys") {
				this.handleHotkeysCommand();
				this.editor.setText("");
				return;
			}
			if (text === "/fork") {
				this.showUserMessageSelector();
				this.editor.setText("");
				return;
			}
			if (text === "/clone") {
				this.editor.setText("");
				await this.handleCloneCommand();
				return;
			}
			if (text === "/tree") {
				this.showTreeSelector();
				this.editor.setText("");
				return;
			}
			if (text === "/login" || text.startsWith("/login ")) {
				const providerRef = text.startsWith("/login ") ? text.slice(7).trim() : undefined;
				this.editor.setText("");
				await this.handleLoginCommand(providerRef);
				return;
			}
			if (text === "/logout") {
				this.showOAuthSelector("logout");
				this.editor.setText("");
				return;
			}
			if (text === "/new") {
				this.editor.setText("");
				await this.handleClearCommand();
				return;
			}
			if (text === "/goal" || text.startsWith("/goal ")) {
				this.editor.setText("");
				await this.handleGoalCommand(text);
				return;
			}
			if (text === "/compact" || text.startsWith("/compact ")) {
				const customInstructions = text.startsWith("/compact ") ? text.slice(9).trim() : undefined;
				this.editor.setText("");
				await this.handleCompactCommand(customInstructions);
				return;
			}
			if (text === "/reload") {
				this.editor.setText("");
				await this.handleReloadCommand();
				return;
			}
			if (text === "/debug") {
				this.handleDebugCommand();
				this.editor.setText("");
				return;
			}
			if (text === "/arminsayshi") {
				this.handleArminSaysHi();
				this.editor.setText("");
				return;
			}
			if (text === "/dementedelves") {
				this.handleDementedDelves();
				this.editor.setText("");
				return;
			}
			if (text === "/quit") {
				this.editor.setText("");
				await this.shutdown();
				return;
			}

			// Handle bash command (! for normal, !! for excluded from context)
			if (text.startsWith("!")) {
				const isExcluded = text.startsWith("!!");
				const command = isExcluded ? text.slice(2).trim() : text.slice(1).trim();
				if (command) {
					if (this.session.isBashRunning) {
						this.showWarning(t("warning.bashAlreadyRunning"));
						this.editor.setText(text);
						return;
					}
					this.editor.addToHistory?.(text);
					await this.handleBashCommand(command, isExcluded);
					this.isBashMode = false;
					this.updateEditorBorderColor();
					return;
				}
			}

			// Queue input during compaction (extension commands execute immediately)
			if (this.session.isCompacting) {
				if (this.isExtensionCommand(text)) {
					this.editor.addToHistory?.(text);
					this.editor.setText("");
					await this.session.prompt(text);
				} else {
					this.queueCompactionMessage(text, "steer");
				}
				return;
			}

			// If streaming, use prompt() with steer behavior
			// This handles extension commands (execute immediately), prompt template expansion, and queueing
			if (this.session.isStreaming) {
				this.editor.addToHistory?.(text);
				this.editor.setText("");
				await this.session.prompt(text, { streamingBehavior: "steer" });
				this.updatePendingMessagesDisplay();
				this.ui.requestRender();
				return;
			}

			// Leave the landing page before provider validation, keeping failed submissions visible.
			this.startConversation(text);

			// Normal message submission
			// First, move any pending bash components to chat
			this.flushPendingBashComponents();

			if (this.onInputCallback) {
				this.onInputCallback(text);
			} else {
				this.pendingUserInputs.push(text);
			}
			this.editor.addToHistory?.(text);
		};
	}

	private subscribeToAgent(): void {
		this.unsubscribe = this.session.subscribe(async (event) => {
			await this.handleEvent(event);
		});
	}

	private async handleEvent(event: AgentSessionEvent): Promise<void> {
		if (!this.isInitialized) {
			await this.init();
		}

		this.footer.invalidate();
		this.programStatus.handleEvent(event);
		this.updateGoalStatus?.();

		switch (event.type) {
			case "agent_start":
				this.pendingTools.clear();
				this.toolUpdateAccumulator.clear();
				// Restore main escape handler if retry handler is still active
				// (retry success event fires later, but we need main handler now)
				if (this.retryEscapeHandler) {
					this.defaultEditor.onEscape = this.retryEscapeHandler;
					this.retryEscapeHandler = undefined;
				}
				// The orchestrator row reads the root's own running state.
				this.scheduleOrchestratorPanelRefresh();
				break;

			case "turn_start":
				if (this.settingsManager.getShowTerminalProgress()) {
					this.ui.terminal.setProgress(true);
				}
				if (this.workingVisible) {
					if (this.activeStatusIndicator?.kind !== "working") {
						this.showWorkingStatusIndicator();
					}
				} else {
					this.clearStatusIndicator();
				}
				this.ui.requestRender();
				break;

			case "queue_update":
				this.updatePendingMessagesDisplay();
				this.ui.requestRender();
				break;

			case "entry_appended":
				if (event.entry.type === "custom") {
					this.addCustomEntryToChat(event.entry);
					this.ui.requestRender();
				} else if (event.entry.type === "usage" && event.entry.kind === "cache_warm") {
					this.addCacheWarmingUsage(event.entry);
					this.ui.requestRender();
				} else if (event.entry.type === "custom_message" && event.entry.display) {
					this.addMessageToChat(
						createCustomMessage(
							event.entry.customType,
							event.entry.content,
							event.entry.display,
							event.entry.details,
							event.entry.timestamp,
						),
					);
					this.ui.requestRender();
				} else if (event.entry.type === "compaction") {
					const entries = this.sessionManager.buildContextEntries();
					if (entries[0]?.id !== event.entry.id) break;
					this.rebuildChatFromDisplayEntries();
					this.footer.invalidate();
					this.ui.requestRender();
				}
				break;

			case "session_info_changed":
				this.updateTerminalTitle();
				this.footer.invalidate();
				this.ui.requestRender();
				break;

			case "thinking_level_changed":
				this.footer.invalidate();
				this.updateEditorBorderColor();
				break;

			case "message_start":
				if (event.message.role === "custom") {
					this.addMessageToChat(event.message);
					this.ui.requestRender();
				} else if (event.message.role === "user") {
					this.addMessageToChat(event.message);
					this.updatePendingMessagesDisplay();
					this.ui.requestRender();
				} else if (event.message.role === "assistant") {
					this.streamingComponent = new AssistantMessageComponent(
						undefined,
						this.hideThinkingBlock,
						this.getMarkdownThemeWithSettings(),
						this.hiddenThinkingLabel,
						this.outputPad,
						this.getMarkdownTransformers(),
						undefined,
						undefined,
						this.showMessageBlock,
					);
					this.activeAssistantBlock = this.streamingComponent;
					if (this.chatContainer.children.length > 0) this.chatContainer.addChild(new Spacer(1));
					this.chatContainer.addChild(this.streamingComponent);
					this.streamingMessage = event.message;
					this.streamingComponent.updateContent(this.streamingMessage, true);
					this.ui.requestRender();
				}
				break;

			case "message_update":
				if (this.streamingComponent && event.message.role === "assistant") {
					this.streamingMessage = event.message;
					this.streamingComponent.updateContent(this.streamingMessage, true);

					for (const content of this.streamingMessage.content) {
						if (content.type === "toolCall") {
							if (isHiddenOrchestrationTool(content.name)) continue;
							if (!this.pendingTools.has(content.id)) {
								const component = new ToolExecutionComponent(
									content.name,
									content.id,
									content.arguments,
									{
										showImages: this.settingsManager.getShowImages(),
										imageWidthCells: this.settingsManager.getImageWidthCells(),
										outputPad: this.outputPad,
										compactActivity: isCompactOrchestrationTool(content.name),
									},
									this.getRegisteredToolDefinition(content.name),
									this.ui,
									this.sessionManager.getCwd(),
								);
								component.setExpanded(this.toolOutputExpanded);
								this.addToolToChat(component);
								this.pendingTools.set(content.id, component);
							} else {
								const component = this.pendingTools.get(content.id);
								if (component) {
									component.updateArgs(content.arguments);
								}
							}
						}
					}
					this.ui.requestRender();
				}
				break;

			case "message_end":
				// Public message_end listeners run just before the session manager persists the message.
				queueMicrotask(() => this.scheduleOrchestratorPanelRefresh());
				if (event.message.role === "user") break;
				if (this.streamingComponent && event.message.role === "assistant") {
					this.streamingMessage = event.message;
					let errorMessage: string | undefined;
					if (this.streamingMessage.stopReason === "aborted") {
						const retryAttempt = this.session.retryAttempt;
						errorMessage =
							retryAttempt > 0
								? tPlural(retryAttempt, "status.abortedAfterOne", "status.abortedAfterMany")
								: t("status.operationAborted");
						this.streamingMessage.errorMessage = errorMessage;
					}
					this.streamingComponent.updateContent(this.streamingMessage, false);

					if (this.streamingMessage.stopReason === "aborted" || this.streamingMessage.stopReason === "error") {
						if (!errorMessage) {
							errorMessage = this.streamingMessage.errorMessage || t("error.error");
						}
						for (const [, component] of this.pendingTools.entries()) {
							component.updateResult({
								content: [{ type: "text", text: errorMessage }],
								isError: true,
							});
						}
						this.pendingTools.clear();
						this.toolUpdateAccumulator.clear();
						this.maybeSuggestBugReport(this.streamingMessage);
					} else {
						// Args are now complete - trigger diff computation for edit tools
						for (const [, component] of this.pendingTools.entries()) {
							component.setArgsComplete();
						}
						this.maybeShowThinkingDropNotice(this.streamingMessage);
						this.maybeShowCacheMissNotice(this.streamingMessage);
					}
					this.streamingComponent = undefined;
					this.streamingMessage = undefined;
					this.footer.invalidate();
				}
				this.ui.requestRender();
				break;

			case "bash_execution_update":
				// The bash execution callback handles TUI output rendering.
				break;

			case "tool_execution_start": {
				if (isHiddenOrchestrationTool(event.toolName)) break;
				// Nested calls (from codemode scripts) are shown inside their parent's row.
				if (event.parentToolCallId) break;
				let component = this.pendingTools.get(event.toolCallId);
				this.toolUpdateAccumulator.delete(event.toolCallId);
				if (!component) {
					component = new ToolExecutionComponent(
						event.toolName,
						event.toolCallId,
						event.args,
						{
							showImages: this.settingsManager.getShowImages(),
							imageWidthCells: this.settingsManager.getImageWidthCells(),
							outputPad: this.outputPad,
							compactActivity: isCompactOrchestrationTool(event.toolName),
						},
						this.getRegisteredToolDefinition(event.toolName),
						this.ui,
						this.sessionManager.getCwd(),
					);
					component.setExpanded(this.toolOutputExpanded);
					this.addToolToChat(component);
					this.pendingTools.set(event.toolCallId, component);
				}
				component.markExecutionStarted();
				this.ui.requestRender();
				break;
			}

			case "tool_execution_update": {
				if (isHiddenOrchestrationTool(event.toolName)) break;
				const component = this.pendingTools.get(event.toolCallId);
				if (component) {
					const result = this.toolUpdateAccumulator.update(event.toolCallId, event.partialResult);
					component.updateResult({ ...result, isError: false }, true);
					this.ui.requestRender();
				}
				break;
			}

			case "tool_execution_end": {
				if (isHiddenOrchestrationTool(event.toolName)) break;
				if (event.isError) this.maybeShowInstallChangeWarning();
				const component = this.pendingTools.get(event.toolCallId);
				if (component) {
					const result = this.toolUpdateAccumulator.finish(event.toolCallId, event.result);
					component.updateResult({ ...result, isError: event.isError, durationMs: event.durationMs });
					this.pendingTools.delete(event.toolCallId);
					this.ui.requestRender();
				}
				break;
			}

			case "agent_end":
				if (this.settingsManager.getShowTerminalProgress()) {
					this.ui.terminal.setProgress(false);
				}
				this.clearStatusIndicator("working");
				if (this.streamingComponent) {
					this.chatContainer.removeChild(this.streamingComponent);
					this.streamingComponent = undefined;
					this.streamingMessage = undefined;
				}
				this.activeAssistantBlock = undefined;
				this.pendingTools.clear();
				this.toolUpdateAccumulator.clear();
				this.scheduleOrchestratorPanelRefresh();

				this.ui.requestRender();
				break;

			case "agent_settled":
				// In orchestration execution stays silent: the user is only notified when a decision
				// actually blocks work (see syncOrchestrationStatus), never because the root settled.
				if (!this.runtimeHost.orchestrator) {
					notifyTaskCompletion(
						this.session,
						event.aborted,
						this.settingsManager.getTaskCompletionNotificationMode(),
						!this.isTerminalWindowFocused(),
					);
				}
				// The orchestrator row reads the root's own running state.
				this.scheduleOrchestratorPanelRefresh();
				await this.checkShutdownRequested();
				break;

			case "compaction_start": {
				if (this.settingsManager.getShowTerminalProgress()) {
					this.ui.terminal.setProgress(true);
				}
				// Keep editor active; submissions are queued during compaction.
				this.autoCompactionEscapeHandler = this.defaultEditor.onEscape;
				this.defaultEditor.onEscape = () => {
					this.session.abortCompaction();
				};
				const colorFn = isEmbeddedStatus(this.editor)
					? (text: string) =>
							(this.editor.borderColor ?? theme.getThinkingBorderColor(this.session.thinkingLevel || "off"))(
								text,
							)
					: undefined;
				this.showStatusIndicator(new CompactionStatusIndicator(this.ui, event.reason, colorFn));
				this.ui.requestRender();
				break;
			}

			case "compaction_end": {
				if (this.settingsManager.getShowTerminalProgress()) {
					this.ui.terminal.setProgress(false);
				}
				if (this.autoCompactionEscapeHandler) {
					this.defaultEditor.onEscape = this.autoCompactionEscapeHandler;
					this.autoCompactionEscapeHandler = undefined;
				}
				this.clearStatusIndicator("compaction");
				if (event.aborted) {
					if (event.reason === "manual") {
						this.showError(t("status.compactionCancelled"));
					} else {
						this.showStatus(t("status.autoCompactionCancelled"));
					}
				} else if (event.result) {
					const entries = this.sessionManager.buildContextEntries();
					if (entries[0]?.type !== "compaction") {
						throw new Error(t("error.compactionMissing"));
					}
					this.rebuildChatFromDisplayEntries();
					this.footer.invalidate();
				} else if (event.errorMessage) {
					if (event.reason === "manual") {
						this.showError(event.errorMessage);
					} else {
						this.chatContainer.addChild(new Spacer(1));
						const errorMessage = event.errorMessage;
						this.chatContainer.addChild(new ThemedText(() => theme.fg("error", errorMessage), 1, 0));
					}
				}
				void this.flushCompactionQueue({ willRetry: event.willRetry });
				this.ui.requestRender();
				break;
			}

			case "auto_retry_start": {
				// Set up escape to abort retry
				this.retryEscapeHandler = this.defaultEditor.onEscape;
				this.defaultEditor.onEscape = () => {
					this.session.abortRetry();
				};
				this.showStatusIndicator(
					new RetryStatusIndicator(this.ui, event.attempt, event.maxAttempts, event.delayMs),
				);
				this.ui.requestRender();
				break;
			}

			case "auto_retry_end": {
				// Restore escape handler
				if (this.retryEscapeHandler) {
					this.defaultEditor.onEscape = this.retryEscapeHandler;
					this.retryEscapeHandler = undefined;
				}
				this.clearStatusIndicator("retry");
				// Show error only on final failure (success shows normal response)
				if (!event.success) {
					this.showError(
						t("error.retryFailed", {
							count: event.attempt,
							error: event.finalError || t("common.unknownError"),
						}),
					);
				}
				this.ui.requestRender();
				break;
			}

			case "summarization_retry_scheduled": {
				this.showError(event.errorMessage);
				this.showStatusIndicator(
					new RetryStatusIndicator(this.ui, event.attempt, event.maxAttempts, event.delayMs),
				);
				this.ui.requestRender();
				break;
			}

			case "summarization_retry_attempt_start": {
				this.clearStatusIndicator("retry");
				if (event.source === "branchSummary") {
					this.showStatusIndicator(new BranchSummaryStatusIndicator(this.ui));
				} else {
					const colorFn = isEmbeddedStatus(this.editor)
						? (text: string) =>
								(this.editor.borderColor ?? theme.getThinkingBorderColor(this.session.thinkingLevel || "off"))(
									text,
								)
						: undefined;
					this.showStatusIndicator(new CompactionStatusIndicator(this.ui, event.reason, colorFn));
				}
				this.ui.requestRender();
				break;
			}

			case "summarization_retry_finished": {
				this.clearStatusIndicator("retry");
				this.ui.requestRender();
				break;
			}
		}
	}

	/** Extract text content from a user message */
	private getUserMessageText(message: Message): string {
		if (message.role !== "user") return "";
		const textBlocks =
			typeof message.content === "string"
				? [{ type: "text", text: message.content }]
				: message.content.filter((c: { type: string }) => c.type === "text");
		return textBlocks.map((c) => (c as { text: string }).text).join("");
	}

	/** Show a managed-tool status update in the chat. */
	private showManagedToolStatus(status: ToolStatus): void {
		if (!this.managedToolStatusStarted) {
			this.chatContainer.addChild(new Spacer(1));
			this.managedToolStatusStarted = true;
		}
		const message = status.type === "warning" ? `Warning: ${status.message}` : status.message;
		const color = status.type === "warning" ? "warning" : "dim";
		this.chatContainer.addChild(new ThemedText(() => theme.fg(color, message), 1, 0));
		this.lastStatusSpacer = undefined;
		this.lastStatusText = undefined;
		this.ui.requestRender();
	}

	/**
	 * Show a status message in the chat.
	 *
	 * If multiple status messages are emitted back-to-back (without anything else being added to the chat),
	 * we update the previous status line instead of appending new ones to avoid log spam.
	 */
	private showStatus(message: string): void {
		const children = this.chatContainer.children;
		const last = children.length > 0 ? children[children.length - 1] : undefined;
		const secondLast = children.length > 1 ? children[children.length - 2] : undefined;

		if (last && secondLast && last === this.lastStatusText && secondLast === this.lastStatusSpacer) {
			this.lastStatusMessage = message;
			this.lastStatusText.invalidate();
			this.ui.requestRender();
			return;
		}

		const spacer = new Spacer(1);
		this.lastStatusMessage = message;
		const text = new ThemedText(() => theme.fg("dim", this.lastStatusMessage), 1, 0);
		this.chatContainer.addChild(spacer);
		this.chatContainer.addChild(text);
		this.lastStatusSpacer = spacer;
		this.lastStatusText = text;
		this.ui.requestRender();
	}

	private addCustomEntryToChat(entry: Extract<SessionEntry, { type: "custom" }>): void {
		const renderer = this.session.extensionRunner.getEntryRenderer(entry.customType);
		if (!renderer) {
			return;
		}
		const component = new CustomEntryComponent(entry, renderer, this.outputPad);
		component.setExpanded(this.toolOutputExpanded);
		if (!component.hasContent()) {
			return;
		}

		if (this.streamingComponent) {
			const streamingIndex = this.chatContainer.children.indexOf(this.streamingComponent);
			if (streamingIndex >= 0) {
				this.chatContainer.insertChild(streamingIndex, component);
				return;
			}
		}

		this.chatContainer.addChild(component);
	}

	private startConversation(text?: string): void {
		if (!this.conversationStarted && this.ui.mode === "fullscreen") {
			this.chatContainer.clear();
			this.activeAssistantBlock = undefined;
		}
		this.conversationStarted = true;
		if (text !== undefined && this.ui.mode === "fullscreen") {
			this.submittedUserMessage = new UserMessageComponent(
				text,
				this.getMarkdownThemeWithSettings(),
				this.outputPad,
				this.getMarkdownTransformers(),
				undefined,
				undefined,
				this.messageTerminalColumns,
			);
			if (this.chatContainer.children.length > 0) this.chatContainer.addChild(new Spacer(1));
			this.chatContainer.addChild(this.submittedUserMessage);
		}
	}

	private addMessageToChat(
		message: AgentMessage,
		options?: { populateHistory?: boolean; messageId?: string; timestamp?: string },
	): AssistantMessageComponent | undefined {
		this.startConversation();
		if (message.role === "user" && this.submittedUserMessage) {
			this.chatContainer.removeChild(this.submittedUserMessage);
			this.submittedUserMessage = undefined;
		}
		switch (message.role) {
			case "bashExecution": {
				const component = new BashExecutionComponent(
					message.command,
					this.ui,
					message.excludeFromContext,
					this.outputPad,
				);
				if (message.output) {
					component.appendOutput(message.output);
				}
				component.setComplete(
					message.exitCode,
					message.cancelled,
					message.truncated ? ({ truncated: true } as TruncationResult) : undefined,
					message.fullOutputPath,
				);
				this.chatContainer.addChild(component);
				break;
			}
			case "custom": {
				if (!message.display || isHiddenOrchestrationMessage(message.customType)) break;
				if (isAgentMessage(message.customType)) {
					this.chatContainer.addChild(new Spacer(1));
					this.chatContainer.addChild(
						new ThemedText(() => theme.fg("muted", formatAgentMessageLine(message)), 1, 0),
					);
					break;
				}
				const renderer = this.session.extensionRunner.getMessageRenderer(message.customType);
				const component = new CustomMessageComponent(
					message,
					renderer,
					this.getMarkdownThemeWithSettings(),
					this.outputPad,
				);
				component.setExpanded(this.toolOutputExpanded);
				this.chatContainer.addChild(component);
				break;
			}
			case "compactionSummary": {
				this.chatContainer.addChild(new Spacer(1));
				const component = new CompactionSummaryMessageComponent(
					message,
					this.getMarkdownThemeWithSettings(),
					this.outputPad,
				);
				component.setExpanded(this.toolOutputExpanded);
				this.chatContainer.addChild(component);
				break;
			}
			case "branchSummary": {
				this.chatContainer.addChild(new Spacer(1));
				const component = new BranchSummaryMessageComponent(
					message,
					this.getMarkdownThemeWithSettings(),
					this.outputPad,
				);
				component.setExpanded(this.toolOutputExpanded);
				this.chatContainer.addChild(component);
				break;
			}
			case "system":
				break;
			case "user": {
				this.activeAssistantBlock = undefined;
				const textContent = this.getUserMessageText(message);
				if (textContent) {
					if (this.chatContainer.children.length > 0) {
						this.chatContainer.addChild(new Spacer(1));
					}
					const skillBlock = parseSkillBlock(textContent);
					if (skillBlock) {
						// Render skill block (collapsible)
						const component = new SkillInvocationMessageComponent(
							skillBlock,
							this.getMarkdownThemeWithSettings(),
							this.outputPad,
						);
						component.setExpanded(this.toolOutputExpanded);
						this.chatContainer.addChild(component);
						// Render user message separately if present
						if (skillBlock.userMessage) {
							this.chatContainer.addChild(new Spacer(1));
							const userComponent = new UserMessageComponent(
								skillBlock.userMessage,
								this.getMarkdownThemeWithSettings(),
								this.outputPad,
								this.getMarkdownTransformers(),
								options?.messageId,
								options?.timestamp,
								this.messageTerminalColumns,
							);
							this.chatContainer.addChild(userComponent);
						}
					} else {
						const userComponent = new UserMessageComponent(
							textContent,
							this.getMarkdownThemeWithSettings(),
							this.outputPad,
							this.getMarkdownTransformers(),
							options?.messageId,
							options?.timestamp,
							this.messageTerminalColumns,
						);
						this.chatContainer.addChild(userComponent);
					}
					if (options?.populateHistory) {
						this.editor.addToHistory?.(textContent);
					}
				}
				break;
			}
			case "assistant": {
				const assistantComponent = new AssistantMessageComponent(
					message,
					this.hideThinkingBlock,
					this.getMarkdownThemeWithSettings(),
					this.hiddenThinkingLabel,
					this.outputPad,
					this.getMarkdownTransformers(),
					options?.messageId,
					options?.timestamp,
					this.showMessageBlock,
				);
				if (this.chatContainer.children.length > 0) this.chatContainer.addChild(new Spacer(1));
				this.chatContainer.addChild(assistantComponent);
				this.activeAssistantBlock = assistantComponent;
				return assistantComponent;
			}
			case "toolResult": {
				// Tool results are rendered inline with tool calls, handled separately
				break;
			}
			default: {
				const _exhaustive: never = message;
			}
		}
		return undefined;
	}

	/** Tool rows belong to the assistant message that requested them, or to the chat when none is active. */
	private addToolToChat(component: ToolExecutionComponent): void {
		if (this.activeAssistantBlock) this.activeAssistantBlock.addTool(component);
		else this.chatContainer.addChild(component);
	}

	private renderSessionItems(
		items: readonly RenderSessionItem[],
		messageMeta?: Map<AgentMessage, { id: string; timestamp: string }>,
		options: { updateFooter?: boolean; populateHistory?: boolean } = {},
	): void {
		this.pendingTools.clear();
		this.toolUpdateAccumulator.clear();
		this.activeAssistantBlock = undefined;
		const renderedPendingTools = new Map<string, ToolExecutionComponent>();
		// Cache misses are not persisted, unlike successful cache-warming usage.
		// Re-derive them and inject them after the assistant messages that paid for them.
		const cacheMisses = this.settingsManager.getShowCacheMissNotices()
			? collectCacheMisses(this.sessionManager.getEntries(), this.session.modelRuntime)
			: new Map<AssistantMessage, CacheMiss>();

		if (options.updateFooter) {
			this.footer.invalidate();
			this.updateEditorBorderColor();
		}

		for (const item of items) {
			if (isCustomSessionEntry(item)) {
				this.addCustomEntryToChat(item);
				continue;
			}
			if (isUsageSessionEntry(item)) {
				this.addCacheWarmingUsage(item);
				continue;
			}
			if (isCompactionCostNotice(item)) {
				this.addCompactionCostNotice(item);
				continue;
			}

			const message = item;
			// Assistant messages need special handling for tool calls
			if (message.role === "assistant") {
				const meta = messageMeta?.get(message);
				const block = this.addMessageToChat(message, {
					messageId: meta?.id,
					timestamp: meta?.timestamp,
				});
				// Render tool call components
				for (const content of message.content) {
					if (content.type === "toolCall") {
						if (isHiddenOrchestrationTool(content.name)) continue;
						const component = new ToolExecutionComponent(
							content.name,
							content.id,
							content.arguments,
							{
								showImages: this.settingsManager.getShowImages(),
								imageWidthCells: this.settingsManager.getImageWidthCells(),
								outputPad: this.outputPad,
								compactActivity: isCompactOrchestrationTool(content.name),
							},
							this.getRegisteredToolDefinition(content.name),
							this.ui,
							this.sessionManager.getCwd(),
						);
						component.setExpanded(this.toolOutputExpanded);
						if (block) block.addTool(component);
						else this.chatContainer.addChild(component);

						if (message.stopReason === "aborted" || message.stopReason === "error") {
							let errorMessage: string;
							if (message.stopReason === "aborted") {
								const retryAttempt = this.session.retryAttempt;
								errorMessage =
									retryAttempt > 0
										? tPlural(retryAttempt, "status.abortedAfterOne", "status.abortedAfterMany")
										: t("status.operationAborted");
							} else {
								errorMessage = message.errorMessage || t("error.error");
							}
							component.updateResult({ content: [{ type: "text", text: errorMessage }], isError: true });
						} else {
							renderedPendingTools.set(content.id, component);
						}
					}
				}
				if (message.stopReason !== "aborted" && message.stopReason !== "error") {
					const miss = cacheMisses.get(message);
					if (miss) this.addCacheMissNotice(miss);
				}
			} else if (message.role === "toolResult") {
				// Match tool results to pending tool components
				const component = renderedPendingTools.get(message.toolCallId);
				if (component) {
					component.updateResult(message);
					renderedPendingTools.delete(message.toolCallId);
				}
			} else {
				// All other messages use standard rendering
				const meta = messageMeta?.get(message);
				this.addMessageToChat(message, {
					...options,
					messageId: meta?.id,
					timestamp: meta?.timestamp,
				});
			}
		}

		for (const [toolCallId, component] of renderedPendingTools) {
			this.pendingTools.set(toolCallId, component);
		}
		if (options.updateFooter) this.orchestratorPanel?.refresh();
		this.ui.requestRender();
	}

	/**
	 * Render session entries to chat. Used for initial load and rebuild after compaction.
	 * @param entries Compaction-aware session entries to render
	 * @param options.updateFooter Update footer state
	 * @param options.populateHistory Add user messages to editor history
	 */
	private renderSessionEntries(
		entries: SessionEntry[],
		options: { updateFooter?: boolean; populateHistory?: boolean } = {},
	): void {
		// Selection coordinates point into the transcript being replaced (#9311).
		this.transcriptScrollView?.selection.clear();
		if (this.renderer instanceof TuiAltScreen) this.renderer.resetTextSelection();
		const messageMeta = new Map<AgentMessage, { id: string; timestamp: string }>();
		const items = entries.flatMap((entry): RenderSessionItem[] => {
			if (entry.type === "custom" || (entry.type === "usage" && entry.kind === "cache_warm")) {
				return [entry];
			}
			const messages = sessionEntryToContextMessages(entry);
			for (const msg of messages) {
				messageMeta.set(msg, { id: entry.id, timestamp: entry.timestamp });
			}
			if ((entry.type === "compaction" || entry.type === "branch_summary") && entry.usage && messages.length > 0) {
				return [...messages, { type: "compaction_cost", kind: entry.type, usage: entry.usage }];
			}
			return messages;
		});
		this.renderSessionItems(items, messageMeta, options);
	}

	private addCacheWarmingUsage(entry: UsageEntry): void {
		if (!this.settingsManager.getShowCacheMissNotices()) return;
		this.chatContainer.addChild(new Spacer(1));
		const usage = formatCacheWarmingUsage(entry);
		this.chatContainer.addChild(new ThemedText(() => theme.fg("dim", usage), 1, 0));
	}

	/**
	 * Render billing usage for a compaction or branch summary. The notice is derived
	 * from persisted summary usage and is not stored as a separate session entry.
	 */
	private addCompactionCostNotice(notice: CompactionCostNotice): void {
		if (!this.settingsManager.getShowCacheMissNotices()) return;

		const { usage } = notice;
		const tokens = usage.input + usage.output + usage.cacheRead + usage.cacheWrite;
		const cost = usage.cost.total >= 0.01 ? ` (~$${usage.cost.total.toFixed(2)})` : "";
		const label = notice.kind === "compaction" ? t("notice.compaction") : t("notice.branchSummary");
		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(
			new ThemedText(
				() => theme.fg("warning", t("notice.tokensBilled", { label, tokens: formatTokens(tokens) }) + cost),
				1,
				0,
			),
		);
	}

	private static countDroppedThinkingBlocks(message: AssistantMessage): number {
		let count = 0;
		for (const diagnostic of message.diagnostics ?? []) {
			if (diagnostic.type !== "anthropic_input_transformations") continue;
			const transformations = diagnostic.details?.transformations;
			if (!Array.isArray(transformations)) continue;
			count += transformations.filter(
				(transformation) =>
					typeof transformation === "object" &&
					transformation !== null &&
					(transformation as Record<string, unknown>).type === "thinking_dropped",
			).length;
		}
		return count;
	}

	private maybeShowThinkingDropNotice(message: AssistantMessage): void {
		if (!this.settingsManager.getShowCacheMissNotices()) return;

		const droppedCount = InteractiveMode.countDroppedThinkingBlocks(message);
		if (droppedCount === 0) return;

		let previousDroppedCount = 0;
		// message_end reaches the UI before the current message is persisted,
		// so the branch's last assistant message is the previous response.
		const branch = this.sessionManager.getBranch();
		for (let i = branch.length - 1; i >= 0; i--) {
			const entry = branch[i];
			if (entry.type === "message" && entry.message.role === "assistant") {
				previousDroppedCount = InteractiveMode.countDroppedThinkingBlocks(entry.message);
				break;
			}
		}
		if (droppedCount <= previousDroppedCount) return;

		const notice = tPlural(droppedCount, "notice.thinkingDroppedOne", "notice.thinkingDroppedMany");
		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new ThemedText(() => theme.fg("warning", notice), 1, 0));
	}

	/**
	 * Show a transcript notice when a completed assistant message paid for a
	 * significant cache miss. Only states observable facts: the miss itself,
	 * a model switch, or an idle gap past the cache TTL.
	 */
	private maybeShowCacheMissNotice(message: AssistantMessage): void {
		if (!this.settingsManager.getShowCacheMissNotices()) return;

		// Entries don't contain `message` yet: message_end fires before persistence.
		const miss = detectCacheMiss(this.sessionManager.getEntries(), message, this.session.modelRuntime);
		if (miss) this.addCacheMissNotice(miss);
	}

	private addCacheMissNotice(miss: CacheMiss): void {
		if (miss.missedTokens < 20_000 && miss.missedCost < 0.1) return;

		const cost = miss.missedCost >= 0.01 ? ` (~$${miss.missedCost.toFixed(2)})` : "";
		const reBilled = t("notice.tokensRebilled", { tokens: formatTokens(miss.missedTokens) }) + cost;
		let label = t("notice.cacheMiss");
		if (miss.modelChanged) {
			label = t("notice.cacheMissAfterModelSwitch");
		} else if (miss.idleMs >= CACHE_TTL_MS) {
			label = t("notice.cacheMissAfterIdle", { minutes: Math.round(miss.idleMs / 60_000) });
		}
		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new ThemedText(() => theme.fg("warning", `${label}: ${reBilled}`), 1, 0));
	}

	renderInitialMessages(): void {
		const entries = this.sessionManager.buildDisplayEntries();
		this.renderSessionEntries(entries, {
			updateFooter: true,
			populateHistory: true,
		});
		this.renderProjectTrustWarningIfNeeded();

		// Show compaction info if session was compacted
		const allEntries = this.sessionManager.getEntries();
		const compactionCount = allEntries.filter((e) => e.type === "compaction").length;
		if (compactionCount > 0) {
			const times = compactionCount === 1 ? t("status.timesOne") : t("status.timesMany", { count: compactionCount });
			this.showStatus(t("status.sessionCompacted", { times }));
		}
	}

	private renderProjectTrustWarningIfNeeded(): void {
		if (this.settingsManager.isProjectTrusted() || !hasTrustRequiringProjectResources(this.sessionManager.getCwd())) {
			return;
		}

		if (this.chatContainer.children.length > 0) {
			this.chatContainer.addChild(new Spacer(1));
		}
		this.chatContainer.addChild(
			new ThemedText(
				() =>
					theme.fg(
						"warning",
						`This project is not trusted. Project ${CONFIG_DIR_NAME} resources and packages are ignored. Use /trust to save a trust decision, then restart pi.`,
					),
				1,
				0,
			),
		);
	}

	async getUserInput(): Promise<string> {
		const queuedInput = this.pendingUserInputs.shift();
		if (queuedInput !== undefined) {
			return queuedInput;
		}

		return new Promise((resolve) => {
			this.onInputCallback = (text: string) => {
				this.onInputCallback = undefined;
				resolve(text);
			};
		});
	}

	private rebuildChatFromMessages(): void {
		this.chatContainer.clear();
		this.conversationStarted = false;
		this.submittedUserMessage = undefined;
		this.renderSessionEntries(this.sessionManager.buildDisplayEntries());
	}

	private rebuildChatFromDisplayEntries(): void {
		this.chatContainer.clear();
		this.renderSessionEntries(this.sessionManager.buildDisplayEntries());
	}

	// =========================================================================
	// Key handlers
	// =========================================================================

	private handleCtrlC(): void {
		const now = Date.now();
		if (now - this.lastSigintTime < 500) {
			void this.shutdown();
		} else {
			this.clearEditor();
			this.lastSigintTime = now;
		}
	}

	private handleCtrlD(): void {
		// Only called when editor is empty (enforced by CustomEditor)
		void this.shutdown();
	}

	/**
	 * Gracefully shutdown the agent.
	 * Stops the TUI before emitting shutdown events so extension UI cleanup cannot
	 * repaint the final frame while the process is exiting.
	 */
	private isShuttingDown = false;

	private async shutdown(options?: { fromSignal?: boolean }): Promise<void> {
		if (this.isShuttingDown) return;
		this.isShuttingDown = true;
		// Keep signal handlers registered until terminal cleanup has completed.
		// `signal-exit` checks the listener list during the same SIGTERM/SIGHUP
		// dispatch and re-sends the signal if only its own listeners remain.

		if (options?.fromSignal) {
			// Signal-triggered shutdown (SIGTERM/SIGHUP). Emit extension cleanup
			// (session_shutdown) BEFORE touching the terminal. Extension teardown
			// such as removing sockets does not write to the tty, so it must not be
			// skipped if a later terminal-restore write fails on a dead or stalled
			// terminal. If the terminal is gone, the restore writes below emit EIO,
			// which the stdout/stderr error handler turns into emergencyTerminalExit;
			// the render loop is already idle, so this cannot hot-spin (see #4144).
			await this.runtimeHost.dispose();
			this.themeController.disableAutoSync();
			await this.ui.terminal.drainInput(1000);
			this.stop();
			process.exit(0);
		}

		// Interactive quit (Ctrl+D, Ctrl+C, /quit, extension shutdown()). Stop the
		// TUI before emitting shutdown events so extension UI cleanup cannot repaint
		// the final frame while the process is exiting.
		// Drain any in-flight Kitty key release events before stopping.
		// This prevents escape sequences from leaking to the parent shell over slow SSH.
		this.themeController.disableAutoSync();
		await this.ui.terminal.drainInput(1000);

		this.stop();
		await this.runtimeHost.dispose();

		const resumeCommand = formatResumeCommand(this.sessionManager);
		if (resumeCommand) {
			const banner = formatExitBanner({
				columns: this.ui.terminal.columns,
				sessionId: this.sessionManager.getSessionId(),
				title: this.sessionManager.getSessionName(),
				resumeCommand,
				color: process.stdout.isTTY === true && !process.env.NO_COLOR,
			});
			await new Promise<void>((resolve) => {
				process.stdout.write(banner, () => resolve());
			});
		}

		process.exit(0);
	}

	private emergencyTerminalExit(): never {
		this.isShuttingDown = true;
		this.unregisterSignalHandlers();
		killTrackedDetachedChildren();
		// The terminal is gone. Do not run normal shutdown because TUI and
		// extension cleanup can write restore sequences and re-trigger EIO.
		process.exit(129);
	}

	/**
	 * Last-resort handler for uncaught exceptions. The TUI puts stdin into raw
	 * mode and hides the cursor; without this handler, an uncaught throw from
	 * anywhere (e.g. an extension's async `ChildProcess.on("exit")` callback)
	 * tears down the process while leaving the terminal in raw mode with no
	 * cursor, requiring `stty sane && reset` to recover.
	 *
	 * Unlike emergencyTerminalExit, the terminal is still alive here, so we
	 * call ui.stop() to restore cooked mode, the cursor, and disable bracketed
	 * paste / Kitty / modifyOtherKeys sequences.
	 */
	private uncaughtCrash(error: Error): never {
		// A dead terminal is not a pi crash. Do not try to restore it or record it.
		if (isDeadTerminalError(error)) {
			this.emergencyTerminalExit();
		}
		if (this.isShuttingDown) {
			process.exit(1);
		}
		this.isShuttingDown = true;
		try {
			this.unregisterSignalHandlers();
		} catch {}
		try {
			killTrackedDetachedChildren();
		} catch {}
		try {
			this.ui.stop();
		} catch {}
		console.error(`${APP_NAME} exiting due to uncaughtException:`);
		console.error(error);
		const extensionHint = this.getCrashExtensionHint(error);
		if (extensionHint) console.error(`\n${extensionHint}`);
		if (this.recordCrash("uncaught_exception", error)) {
			console.error(`\n${this.crashReportInstructions()}`);
		}
		process.exit(1);
	}

	/**
	 * Check if shutdown was requested and perform shutdown if so.
	 */
	private async checkShutdownRequested(): Promise<void> {
		if (!this.shutdownRequested) return;
		await this.shutdown();
	}

	private registerSignalHandlers(): void {
		this.unregisterSignalHandlers();

		const signals: NodeJS.Signals[] = ["SIGTERM"];
		if (process.platform !== "win32") {
			signals.push("SIGHUP");
		}

		for (const signal of signals) {
			const handler = () => {
				// SIGHUP no longer hard-exits: graceful shutdown emits session_shutdown
				// first, then attempts terminal restore. A genuinely dead terminal
				// surfaces as an EIO on the restore writes, which the stdout/stderr
				// error handler converts into emergencyTerminalExit (see #4144, #5080).
				killTrackedDetachedChildren();
				void this.shutdown({ fromSignal: true });
			};
			process.prependListener(signal, handler);
			this.signalCleanupHandlers.push(() => process.off(signal, handler));
		}

		const terminalErrorHandler = (error: Error) => {
			if (isDeadTerminalError(error)) {
				this.emergencyTerminalExit();
			}
			throw error;
		};
		// stdin needs the handler too: once the terminal is gone, reads and setRawMode
		// fail with EIO (orphaned background process group) or ENOTTY (revoked tty).
		// Node emits these as stream errors, which are uncaught without a listener.
		for (const stream of [process.stdin, process.stdout, process.stderr]) {
			stream.on("error", terminalErrorHandler);
			this.signalCleanupHandlers.push(() => stream.off("error", terminalErrorHandler));
		}

		// Restore the terminal before the process dies on any uncaught throw.
		// Without this, an unhandled exception from extension code (or anywhere
		// in pi) leaves the terminal in raw mode with no cursor.
		const uncaughtExceptionHandler = (error: Error) => this.uncaughtCrash(error);
		process.prependListener("uncaughtException", uncaughtExceptionHandler);
		this.signalCleanupHandlers.push(() => process.off("uncaughtException", uncaughtExceptionHandler));
	}

	private unregisterSignalHandlers(): void {
		for (const cleanup of this.signalCleanupHandlers) {
			cleanup();
		}
		this.signalCleanupHandlers = [];
	}

	private handleCtrlZ(): void {
		if (process.platform === "win32") {
			this.showStatus(t("status.suspendUnsupported"));
			return;
		}

		// Keep the event loop alive while suspended. Without this, stopping the TUI
		// can leave Node with no ref'ed handles, causing the process to exit on fg
		// before the SIGCONT handler gets a chance to restore the terminal.
		const suspendKeepAlive = setInterval(() => {}, 2 ** 30);

		// Ignore SIGINT while suspended so Ctrl+C in the terminal does not
		// kill the backgrounded process. The handler is removed on resume.
		const ignoreSigint = () => {};
		process.on("SIGINT", ignoreSigint);

		// Set up handler to restore TUI when resumed
		process.once("SIGCONT", () => {
			clearInterval(suspendKeepAlive);
			process.removeListener("SIGINT", ignoreSigint);
			this.ui.start();
			this.ui.requestRender(true);
		});

		try {
			// Stop the TUI (restore terminal to normal mode)
			this.ui.stop();

			// Send SIGTSTP to process group (pid=0 means all processes in group)
			process.kill(0, "SIGTSTP");
		} catch (error) {
			clearInterval(suspendKeepAlive);
			process.removeListener("SIGINT", ignoreSigint);
			throw error;
		}
	}

	private async handleFollowUp(): Promise<void> {
		const text = (this.editor.getExpandedText?.() ?? this.editor.getText()).trim();
		if (!text) return;

		// Queue input during compaction (extension commands execute immediately)
		if (this.session.isCompacting) {
			if (this.isExtensionCommand(text)) {
				this.editor.addToHistory?.(text);
				this.editor.setText("");
				await this.session.prompt(text);
			} else {
				this.queueCompactionMessage(text, "followUp");
			}
			return;
		}

		// Alt+Enter queues a follow-up message (waits until agent finishes)
		// This handles extension commands (execute immediately), prompt template expansion, and queueing
		if (this.session.isStreaming) {
			this.editor.addToHistory?.(text);
			this.editor.setText("");
			await this.session.prompt(text, { streamingBehavior: "followUp" });
			this.updatePendingMessagesDisplay();
			this.ui.requestRender();
		}
		// If not streaming, Alt+Enter acts like regular Enter (trigger onSubmit)
		else if (this.editor.onSubmit) {
			this.editor.setText("");
			this.editor.onSubmit(text);
		}
	}

	private handleDequeue(): void {
		const restored = this.restoreQueuedMessagesToEditor();
		if (restored === 0) {
			this.showStatus(t("status.noQueuedMessages"));
		} else {
			this.showStatus(
				tPlural(restored, "status.restoredQueuedOne", "status.restoredQueuedMany", {
					count: restored,
				}),
			);
		}
	}

	private updateEditorBorderColor(): void {
		if (this.isBashMode) {
			this.editor.borderColor = theme.getBashModeBorderColor();
		} else {
			const level = this.session.thinkingLevel || "off";
			this.editor.borderColor = theme.getThinkingBorderColor(level);
		}
		this.activeStatusIndicator?.invalidate();
		this.ui.requestRender();
	}

	private cycleThinkingLevel(): void {
		const newLevel = this.session.cycleThinkingLevel();
		if (newLevel === undefined) {
			this.showStatus(t("status.modelNoThinking"));
		} else {
			this.footer.invalidate();
			this.updateEditorBorderColor();
			this.showStatus(t("status.thinkingLevel", { level: newLevel }));
		}
	}

	private async cycleModel(direction: "forward" | "backward"): Promise<void> {
		try {
			const result = await this.session.cycleModel(direction, { persist: true });
			if (result === undefined) {
				const msg =
					this.session.scopedModels.length > 0
						? t("status.onlyOneModelInScope")
						: t("status.onlyOneModelAvailable");
				this.showStatus(msg);
			} else {
				this.footer.invalidate();
				this.updateEditorBorderColor();
				const thinkingStr =
					result.model.reasoning && result.thinkingLevel !== "off"
						? t("status.thinkingSuffix", { level: result.thinkingLevel })
						: "";
				this.showStatus(
					t("status.switchedTo", {
						model: result.model.name || result.model.id,
						thinking: thinkingStr,
					}),
				);
				void this.maybeWarnAboutAnthropicSubscriptionAuth(result.model);
			}
		} catch (error) {
			this.showError(error instanceof Error ? error.message : String(error));
		}
	}

	private toggleToolOutputExpansion(): void {
		this.setToolsExpanded(!this.toolOutputExpanded);
	}

	private setToolsExpanded(expanded: boolean): void {
		if (expanded === this.toolOutputExpanded) return;

		this.toolOutputExpanded = expanded;
		const activeHeader = this.customHeader ?? this.builtInHeader;
		if (isExpandable(activeHeader)) {
			activeHeader.setExpanded(expanded);
		}
		for (const container of [this.loadedResourcesContainer]) {
			for (const child of container.children) {
				if (isExpandable(child)) {
					child.setExpanded(expanded);
				}
			}
		}
		for (const child of chatComponents(this.chatContainer)) {
			if (isExpandable(child)) {
				child.setExpanded(expanded);
			}
		}
		this.showStatus(t("status.toolOutput", { state: expanded ? t("status.expanded") : t("status.collapsed") }));
	}

	/** Update rendered assistant messages without rebuilding live tool components. */
	private updateThinkingBlockVisibility(): void {
		for (const child of chatComponents(this.chatContainer)) {
			if (child instanceof AssistantMessageComponent) {
				child.setHideThinkingBlock(this.hideThinkingBlock);
			}
		}
		this.ui.requestRender();
	}

	private toggleThinkingBlockVisibility(): void {
		this.hideThinkingBlock = !this.hideThinkingBlock;
		this.settingsManager.setHideThinkingBlock(this.hideThinkingBlock);
		this.updateThinkingBlockVisibility();
		this.showStatus(
			t("status.thinkingBlocks", { state: this.hideThinkingBlock ? t("status.hidden") : t("status.visible") }),
		);
	}

	private async handleOpenExternalEditor(): Promise<void> {
		const editorCmd = this.settingsManager.getExternalEditorCommand();
		const content = this.editor.getExpandedText?.() ?? this.editor.getText();
		this.ui.stop();
		try {
			const result = await editInExternalEditor({
				command: editorCmd,
				content,
			});
			if (result.status === "complete") {
				this.editor.setText(result.content);
			}
		} finally {
			this.ui.start();
			this.ui.requestRender(true);
		}
	}

	// =========================================================================
	// UI helpers
	// =========================================================================

	clearEditor(): void {
		this.editor.setText("");
		this.ui.requestRender();
	}

	showError(errorMessage: string): void {
		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new ThemedText(() => theme.fg("error", `Error: ${errorMessage}`), this.outputPad, 0));
		this.ui.requestRender();
	}

	showWarning(warningMessage: string): void {
		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new ThemedText(() => theme.fg("warning", `Warning: ${warningMessage}`), 1, 0));
		this.ui.requestRender();
	}

	showNewVersionNotification(release: LatestVanoraRelease): void {
		const updateInstruction = () =>
			theme.fg("muted", t("update.newVersion", { version: release.version })) +
			theme.fg("accent", `${APP_NAME} update`);
		const changelogUrl = "https://pi.dev/changelog";
		const changelogLine = () => {
			const changelogLink = getCapabilities().hyperlinks
				? hyperlink(theme.fg("accent", changelogUrl), changelogUrl)
				: theme.fg("accent", changelogUrl);
			return theme.fg("muted", t("update.changelog")) + changelogLink;
		};
		const note = release.note?.trim();

		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new DynamicBorder((text) => theme.fg("warning", text)));
		this.chatContainer.addChild(
			new ThemedText(
				() => `${theme.bold(theme.fg("warning", t("update.available")))}\n${updateInstruction()}`,
				1,
				0,
			),
		);
		if (note) {
			this.chatContainer.addChild(new Spacer(1));
			this.chatContainer.addChild(
				new Markdown(note, 1, 0, this.getMarkdownThemeWithSettings(), {
					color: (text) => theme.fg("muted", text),
				}),
			);
			this.chatContainer.addChild(new Spacer(1));
		}
		this.chatContainer.addChild(new ThemedText(changelogLine, 1, 0));
		this.chatContainer.addChild(new DynamicBorder((text) => theme.fg("warning", text)));
		this.ui.requestRender();
	}

	showPackageUpdateNotification(packages: string[]): void {
		const updateInstruction = () =>
			theme.fg("muted", t("update.packageInstruction")) + theme.fg("accent", `${APP_NAME} update --extensions`);
		const packageLines = packages.map((pkg) => `- ${pkg}`).join("\n");

		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new DynamicBorder((text) => theme.fg("warning", text)));
		this.chatContainer.addChild(
			new ThemedText(
				() =>
					`${theme.bold(theme.fg("warning", t("update.packagesAvailable")))}\n${updateInstruction()}\n${theme.fg("muted", t("update.packages"))}\n${packageLines}`,
				1,
				0,
			),
		);
		this.chatContainer.addChild(new DynamicBorder((text) => theme.fg("warning", text)));
		this.ui.requestRender();
	}

	/**
	 * Get all queued messages (read-only).
	 * Combines session queue and compaction queue.
	 */
	private getAllQueuedMessages(): { steering: string[]; followUp: string[] } {
		return {
			steering: [
				...this.session.getSteeringMessages(),
				...this.compactionQueuedMessages.filter((msg) => msg.mode === "steer").map((msg) => msg.text),
			],
			followUp: [
				...this.session.getFollowUpMessages(),
				...this.compactionQueuedMessages.filter((msg) => msg.mode === "followUp").map((msg) => msg.text),
			],
		};
	}

	/**
	 * Clear all queued messages and return their contents.
	 * Clears both session queue and compaction queue.
	 */
	private clearAllQueues(): { steering: string[]; followUp: string[] } {
		const { steering, followUp } = this.session.clearQueue();
		const compactionSteering = this.compactionQueuedMessages
			.filter((msg) => msg.mode === "steer")
			.map((msg) => msg.text);
		const compactionFollowUp = this.compactionQueuedMessages
			.filter((msg) => msg.mode === "followUp")
			.map((msg) => msg.text);
		this.compactionQueuedMessages = [];
		return {
			steering: [...steering, ...compactionSteering],
			followUp: [...followUp, ...compactionFollowUp],
		};
	}

	private updatePendingMessagesDisplay(): void {
		this.pendingMessagesContainer.clear();
		const { steering: steeringMessages, followUp: followUpMessages } = this.getAllQueuedMessages();
		if (steeringMessages.length > 0 || followUpMessages.length > 0) {
			this.pendingMessagesContainer.addChild(new Spacer(1));
			for (const message of steeringMessages) {
				const text = theme.fg("dim", `Steering: ${message}`);
				this.pendingMessagesContainer.addChild(new TruncatedText(text, 1, 0));
			}
			for (const message of followUpMessages) {
				const text = theme.fg("dim", `Follow-up: ${message}`);
				this.pendingMessagesContainer.addChild(new TruncatedText(text, 1, 0));
			}
			const dequeueHint = this.getAppKeyDisplay("app.message.dequeue");
			const hintText = theme.fg("dim", `↳ ${dequeueHint} to edit all queued messages`);
			this.pendingMessagesContainer.addChild(new TruncatedText(hintText, 1, 0));
		}
	}

	private restoreQueuedMessagesToEditor(options?: { abort?: boolean; currentText?: string }): number {
		const { steering, followUp } = this.clearAllQueues();
		const allQueued = [...steering, ...followUp];
		if (allQueued.length === 0) {
			this.updatePendingMessagesDisplay();
			if (options?.abort) {
				void this.session.abort();
			}
			return 0;
		}
		const queuedText = allQueued.join("\n\n");
		const currentText = options?.currentText ?? this.editor.getText();
		const combinedText = [queuedText, currentText].filter((t) => t.trim()).join("\n\n");
		this.editor.setText(combinedText);
		this.updatePendingMessagesDisplay();
		if (options?.abort) {
			void this.session.abort();
		}
		return allQueued.length;
	}

	private queueCompactionMessage(text: string, mode: "steer" | "followUp"): void {
		this.compactionQueuedMessages.push({ text, mode });
		this.editor.addToHistory?.(text);
		this.editor.setText("");
		this.updatePendingMessagesDisplay();
		this.showStatus(t("status.queuedAfterCompaction"));
	}

	private isExtensionCommand(text: string): boolean {
		if (!text.startsWith("/")) return false;

		const extensionRunner = this.session.extensionRunner;

		const spaceIndex = text.indexOf(" ");
		const commandName = spaceIndex === -1 ? text.slice(1) : text.slice(1, spaceIndex);
		return !!extensionRunner.getCommand(commandName);
	}

	private async flushCompactionQueue(options?: { willRetry?: boolean }): Promise<void> {
		if (this.compactionQueuedMessages.length === 0) {
			return;
		}

		const queuedMessages = [...this.compactionQueuedMessages];
		this.compactionQueuedMessages = [];
		this.updatePendingMessagesDisplay();

		const restoreQueue = (error: unknown) => {
			this.session.clearQueue();
			this.compactionQueuedMessages = queuedMessages;
			this.updatePendingMessagesDisplay();
			this.showError(
				tPlural(queuedMessages.length, "error.sendQueuedOne", "error.sendQueuedMany", {
					error: error instanceof Error ? error.message : String(error),
				}),
			);
		};

		try {
			if (options?.willRetry) {
				// When retry is pending, queue messages for the retry turn
				for (const message of queuedMessages) {
					if (this.isExtensionCommand(message.text)) {
						await this.session.prompt(message.text);
					} else if (message.mode === "followUp") {
						await this.session.followUp(message.text);
					} else {
						await this.session.steer(message.text);
					}
				}
				this.updatePendingMessagesDisplay();
				return;
			}

			// Find first non-extension-command message to use as prompt
			const firstPromptIndex = queuedMessages.findIndex((message) => !this.isExtensionCommand(message.text));
			if (firstPromptIndex === -1) {
				// All extension commands - execute them all
				for (const message of queuedMessages) {
					await this.session.prompt(message.text);
				}
				return;
			}

			// Execute any extension commands before the first prompt
			const preCommands = queuedMessages.slice(0, firstPromptIndex);
			const firstPrompt = queuedMessages[firstPromptIndex];
			const rest = queuedMessages.slice(firstPromptIndex + 1);

			for (const message of preCommands) {
				await this.session.prompt(message.text);
			}

			// Start a prompt when idle, or queue it into a run still finishing compaction.
			const promptPromise = this.session
				.prompt(firstPrompt.text, { streamingBehavior: firstPrompt.mode })
				.catch((error) => {
					restoreQueue(error);
				});

			// Queue remaining messages
			for (const message of rest) {
				if (this.isExtensionCommand(message.text)) {
					await this.session.prompt(message.text);
				} else if (message.mode === "followUp") {
					await this.session.followUp(message.text);
				} else {
					await this.session.steer(message.text);
				}
			}
			this.updatePendingMessagesDisplay();
			void promptPromise;
		} catch (error) {
			restoreQueue(error);
		}
	}

	/** Move pending bash components from pending area to chat */
	private flushPendingBashComponents(): void {
		for (const component of this.pendingBashComponents) {
			this.pendingMessagesContainer.removeChild(component);
			this.chatContainer.addChild(component);
		}
		this.pendingBashComponents = [];
	}

	// =========================================================================
	// Selectors
	// =========================================================================

	private disposeActiveSelector(): void {
		const dispose = this.activeSelectorDispose;
		this.activeSelectorToken = undefined;
		this.activeSelectorDispose = undefined;
		dispose?.();
	}

	/**
	 * Shows a selector component in place of the editor.
	 * @param create Factory that receives a `done` callback and returns the component and focus target
	 */
	private showSelector(
		create: (done: () => void) => { component: Component; focus: Component; dispose?: () => void },
	): void {
		const token = {};
		let dispose: (() => void) | undefined;
		const done = () => {
			dispose?.();
			if (this.activeSelectorToken !== token) return;
			this.activeSelectorToken = undefined;
			this.activeSelectorDispose = undefined;
			this.restoreEditorSlot();
		};
		const created = create(done);
		dispose = created.dispose;
		this.disposeActiveSelector();
		this.activeSelectorToken = token;
		this.activeSelectorDispose = dispose;
		this.setEditorSlot(created.component, created.focus);
	}

	private showSettingsSelector(): void {
		this.showSelector((done) => {
			let selector: SettingsSelectorComponent | undefined;
			const defaultProvider = this.settingsManager.getDefaultProvider();
			const defaultModelId = this.settingsManager.getDefaultModel();
			const defaultModel =
				defaultProvider && defaultModelId ? `${defaultProvider}/${defaultModelId}` : t("common.notSet");
			selector = new SettingsSelectorComponent(
				{
					autoCompact: this.session.autoCompactionEnabled,
					defaultModel,
					currentModel: this.session.model,
					availableDefaultModels: this.session.modelRuntime.getAvailableSnapshot(),
					showImages: this.settingsManager.getShowImages(),
					imageWidthCells: this.settingsManager.getImageWidthCells(),
					autoResizeImages: this.settingsManager.getImageAutoResize(),
					blockImages: this.settingsManager.getBlockImages(),
					enableSkillCommands: this.settingsManager.getEnableSkillCommands(),
					enableOrchestration: this.settingsManager.getEnableOrchestration(),
					steeringMode: this.session.steeringMode,
					followUpMode: this.session.followUpMode,
					transport: this.settingsManager.getTransport(),
					sessionShareDestination: this.settingsManager.getSessionShareDestination(),
					httpIdleTimeoutMs: this.settingsManager.getHttpIdleTimeoutMs(),
					cacheWarmingMode: this.settingsManager.getCacheWarmingMode(),
					thinkingLevel: this.settingsManager.getDefaultThinkingLevel() ?? DEFAULT_THINKING_LEVEL,
					availableThinkingLevels: [...THINKING_LEVEL_OPTIONS],
					modelThinkingLevels: this.settingsManager.getAllModelThinkingLevels(),
					currentTheme: this.themeController.getThemeSelection() || SYSTEM_THEME_NAME,
					terminalTheme: this.themeController.getTerminalTheme(),
					availableThemes: getAvailableThemes(),
					hideThinkingBlock: this.hideThinkingBlock,
					mermaidRenderingMode: this.settingsManager.getMermaidRenderingMode(),
					collapseChangelog: this.settingsManager.getCollapseChangelog(),
					enableInstallTelemetry: this.settingsManager.getEnableInstallTelemetry(),
					doubleEscapeAction: this.settingsManager.getDoubleEscapeAction(),
					treeFilterMode: this.settingsManager.getTreeFilterMode(),
					showHardwareCursor: this.settingsManager.getShowHardwareCursor(),
					showCacheMissNotices: this.settingsManager.getShowCacheMissNotices(),
					defaultProjectTrust: this.settingsManager.getDefaultProjectTrust(),
					editorPaddingX: this.settingsManager.getEditorPaddingX(),
					outputPad: this.settingsManager.getOutputPad(),
					autocompleteMaxVisible: this.settingsManager.getAutocompleteMaxVisible(),
					quietStartup: this.settingsManager.getQuietStartup(),
					clearOnShrink: this.settingsManager.getClearOnShrink(),
					showTerminalProgress: this.settingsManager.getShowTerminalProgress(),
					taskCompletionNotificationMode: this.settingsManager.getTaskCompletionNotificationMode(),
					tuiMode: this.ui.mode,
					fullscreenScrollbar: this.settingsManager.getFullscreenScrollbar(),
					fullscreenCopyOnSelect: this.settingsManager.getFullscreenCopyOnSelect(),
					fullscreenWheelScrollLines: this.settingsManager.getFullscreenWheelScrollLines(),
					warnings: this.settingsManager.getWarnings(),
					language: this.settingsManager.getLanguage(),
				},
				{
					onAutoCompactChange: (enabled) => {
						this.session.setAutoCompactionEnabled(enabled);
						this.footer.setAutoCompactEnabled(enabled);
					},
					onShowImagesChange: (enabled) => {
						this.settingsManager.setShowImages(enabled);
						for (const child of chatComponents(this.chatContainer)) {
							if (child instanceof ToolExecutionComponent) {
								child.setShowImages(enabled);
							}
						}
					},
					onImageWidthCellsChange: (width) => {
						this.settingsManager.setImageWidthCells(width);
						for (const child of chatComponents(this.chatContainer)) {
							if (child instanceof ToolExecutionComponent) {
								child.setImageWidthCells(width);
							}
						}
					},
					onAutoResizeImagesChange: (enabled) => {
						this.settingsManager.setImageAutoResize(enabled);
					},
					onBlockImagesChange: (blocked) => {
						this.settingsManager.setBlockImages(blocked);
					},
					onEnableSkillCommandsChange: (enabled) => {
						this.settingsManager.setEnableSkillCommands(enabled);
						this.setupAutocompleteProvider();
					},
					onEnableOrchestrationChange: (enabled) => {
						this.settingsManager.setEnableOrchestration(enabled);
					},
					onSteeringModeChange: (mode) => {
						this.session.setSteeringMode(mode);
					},
					onFollowUpModeChange: (mode) => {
						this.session.setFollowUpMode(mode);
					},
					onTransportChange: (transport) => {
						this.settingsManager.setTransport(transport);
						this.session.agent.transport = transport;
					},
					onSessionShareDestinationChange: (destination) => {
						this.settingsManager.setSessionShareDestination(destination);
					},
					onHttpIdleTimeoutMsChange: (timeoutMs) => {
						this.settingsManager.setHttpIdleTimeoutMs(timeoutMs);
						configureHttpDispatcher(timeoutMs);
						this.showStatus(t("status.httpIdleTimeout", { timeout: formatHttpIdleTimeoutMs(timeoutMs) }));
					},
					onCacheWarmingModeChange: (mode) => {
						this.session.setCacheWarmingMode(mode);
						this.showStatus(t("status.cacheWarming", { mode }));
					},
					onModelThinkingLevelChange: (provider, modelId, level) => {
						this.settingsManager.setModelThinkingLevel(provider, modelId, level);
						// If the override is for the current model, apply it to the session too
						const current = this.session.model;
						if (current && current.provider === provider && current.id === modelId) {
							this.session.setThinkingLevel(level);
							this.footer.invalidate();
							this.updateEditorBorderColor();
						}
					},
					onModelThinkingLevelRemove: (provider, modelId) => {
						this.settingsManager.removeModelThinkingLevel(provider, modelId);
						// If the override was for the current model, revert to global default
						const current = this.session.model;
						if (current && current.provider === provider && current.id === modelId) {
							const globalDefault = this.settingsManager.getDefaultThinkingLevel() ?? DEFAULT_THINKING_LEVEL;
							this.session.setThinkingLevel(globalDefault);
							this.footer.invalidate();
							this.updateEditorBorderColor();
						}
					},
					onThemeChange: (themeSetting) => {
						this.settingsManager.setTheme(themeSetting);
						this.themeController.setThemeSetting(themeSetting);
					},
					onThemePreview: (themeName) => this.themeController.preview(themeName),
					onHideThinkingBlockChange: (hidden) => {
						this.hideThinkingBlock = hidden;
						this.settingsManager.setHideThinkingBlock(hidden);
						this.updateThinkingBlockVisibility();
					},
					onMermaidRenderingModeChange: (mode) => {
						this.settingsManager.setMermaidRenderingMode(mode);
						this.chatContainer.invalidate();
						this.ui.requestRender();
					},
					onShowCacheMissNoticesChange: (shown) => {
						this.settingsManager.setShowCacheMissNotices(shown);
						this.rebuildChatFromMessages();
					},
					onCollapseChangelogChange: (collapsed) => {
						this.settingsManager.setCollapseChangelog(collapsed);
					},
					onEnableInstallTelemetryChange: (enabled) => {
						this.settingsManager.setEnableInstallTelemetry(enabled);
					},
					onQuietStartupChange: (quiet) => {
						this.settingsManager.setQuietStartup(quiet);
					},
					onDefaultProjectTrustChange: (defaultProjectTrust) => {
						this.settingsManager.setDefaultProjectTrust(defaultProjectTrust);
					},
					onDoubleEscapeActionChange: (action) => {
						this.settingsManager.setDoubleEscapeAction(action);
					},
					onTreeFilterModeChange: (mode) => {
						this.settingsManager.setTreeFilterMode(mode);
					},
					onShowHardwareCursorChange: (enabled) => {
						this.settingsManager.setShowHardwareCursor(enabled);
						this.ui.setShowHardwareCursor(enabled);
					},
					onEditorPaddingXChange: (padding) => {
						this.settingsManager.setEditorPaddingX(padding);
						this.defaultEditor.setPaddingX(padding);
						if (this.editor !== this.defaultEditor && this.editor.setPaddingX !== undefined) {
							this.editor.setPaddingX(padding);
						}
					},
					onOutputPadChange: (padding) => {
						this.settingsManager.setOutputPad(padding);
						this.outputPad = padding;
						for (const child of this.pendingMessagesContainer.children) {
							if ("setOutputPad" in child && typeof child.setOutputPad === "function") {
								child.setOutputPad(padding);
							}
						}
						for (const child of chatComponents(this.chatContainer)) {
							if ("setOutputPad" in child && typeof child.setOutputPad === "function") {
								child.setOutputPad(padding);
							}
						}
						this.ui.requestRender();
					},
					onAutocompleteMaxVisibleChange: (maxVisible) => {
						this.settingsManager.setAutocompleteMaxVisible(maxVisible);
						this.defaultEditor.setAutocompleteMaxVisible(maxVisible);
						if (this.editor !== this.defaultEditor && this.editor.setAutocompleteMaxVisible !== undefined) {
							this.editor.setAutocompleteMaxVisible(maxVisible);
						}
					},
					onClearOnShrinkChange: (enabled) => {
						this.settingsManager.setClearOnShrink(enabled);
						this.ui.setClearOnShrink(enabled);
						if (!enabled && !this.activeStatusIndicator) {
							this.statusContainer.clear();
						}
					},
					onShowTerminalProgressChange: (enabled) => {
						this.settingsManager.setShowTerminalProgress(enabled);
					},
					onTaskCompletionNotificationModeChange: (mode) => {
						this.settingsManager.setTaskCompletionNotificationMode(mode);
					},
					onTuiModeChange: (mode) => {
						if (!this.switchTuiMode(mode)) {
							selector?.getSettingsList().updateValue("tui-mode", this.ui.mode);
							this.showStatus(t("status.closeOverlaysForTuiMode"));
							return;
						}
						this.settingsManager.setTuiMode(mode);
						if (!this.activeStatusIndicator) this.statusContainer.clear();
						this.showStatus(t("status.tuiMode", { mode }));
					},
					onFullscreenScrollbarChange: (mode) => {
						this.settingsManager.setFullscreenScrollbar(mode);
						this.applyFullscreenScrollbarSetting();
					},
					onFullscreenCopyOnSelectChange: (enabled) => {
						this.settingsManager.setFullscreenCopyOnSelect(enabled);
						if (this.renderer instanceof TuiAltScreen) this.renderer.setCopyOnSelect(enabled);
					},
					onFullscreenWheelScrollLinesChange: (lines) => {
						this.settingsManager.setFullscreenWheelScrollLines(lines);
						if (this.renderer instanceof TuiAltScreen) this.renderer.setWheelScrollLines(lines);
					},
					onWarningsChange: (warnings) => {
						this.settingsManager.setWarnings(warnings);
					},
					onLanguageChange: (language) => {
						this.settingsManager.setLanguage(language);
						applyLanguageSetting(language);
						this.rebuildChatFromMessages();
						this.showLoadedResources({ showDiagnosticsWhenQuiet: true });
						this.setupAutocompleteProvider();
						this.footer.invalidate();
						this.updateEditorBorderColor();
						this.showStatus(
							t("language.changed", {
								language: language === "auto" ? t("language.auto") : t(`language.${language}`),
							}),
						);
						// Reopen so the settings labels are re-rendered in the new language.
						this.showSettingsSelector();
					},
					onCancel: () => {
						done();
						this.ui.requestRender();
					},
				},
			);
			return { component: selector, focus: selector.getSettingsList() };
		});
	}

	private handleThinkingCommand(searchTerm?: string): void {
		const availableLevels = this.session.getAvailableThinkingLevels();
		if (!searchTerm) {
			this.showThinkingSelector();
			return;
		}

		const normalized = searchTerm.trim().toLowerCase();
		const level = availableLevels.find((candidate) => candidate.toLowerCase() === normalized);
		if (!level) {
			this.showError(t("error.unknownThinkingLevel", { level: searchTerm, levels: availableLevels.join(", ") }));
			return;
		}

		this.selectThinkingLevel(level, false);
	}

	private selectThinkingLevel(level: ThinkingLevel, persist: boolean): void {
		try {
			this.session.setThinkingLevel(level, { persist });
			this.footer.invalidate();
			this.updateEditorBorderColor();
			this.showStatus(persist ? t("status.defaultThinkingLevel", { level }) : t("status.thinkingLevel", { level }));
		} catch (error) {
			this.showError(error instanceof Error ? error.message : String(error));
		}
	}

	private showThinkingSelector(): void {
		this.showSelector((done) => {
			const selectLevel = (level: ThinkingLevel, persist: boolean) => {
				this.selectThinkingLevel(level, persist);
				done();
			};
			const selector = new ThinkingSelectorComponent(
				this.session.thinkingLevel ?? DEFAULT_THINKING_LEVEL,
				this.session.getAvailableThinkingLevels(),
				(level) => selectLevel(level, false),
				() => {
					done();
					this.ui.requestRender();
				},
				(level) => selectLevel(level, true),
				this.settingsManager.getDefaultThinkingLevel() ?? DEFAULT_THINKING_LEVEL,
			);
			return { component: selector, focus: selector };
		});
	}

	private printRolesText(message: string): void {
		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new ThemedText(() => theme.fg("dim", message), 1, 0));
		this.ui.requestRender();
	}

	private handleOrchestratorCommand(args: string): void {
		const parsed = parseOrchestratorCommand(args);
		if (parsed.kind === "invalid") {
			this.printRolesText(t("orchestrator.toggle.usage", { command: ORCHESTRATOR_COMMAND }));
			return;
		}
		const enabled = parsed.kind === "toggle" ? !this.settingsManager.getEnableOrchestration() : parsed.enabled;
		this.settingsManager.setEnableOrchestration(enabled);
		const state = enabled ? t("orchestrator.toggle.enabled") : t("orchestrator.toggle.disabled");
		this.printRolesText(`${state}\n${t("orchestrator.toggle.futureOnly")}`);
	}

	private async handleRolesCommand(args: string): Promise<boolean> {
		const parsed = parseRolesCommand(args);
		if (parsed.kind === "error") {
			this.showError(parsed.message);
			return true;
		}

		if (parsed.kind === "list") {
			if (args.trim().length === 0) {
				this.showRolesFlow();
				return true;
			}
			this.printRolesText(
				formatRolesTable(
					AGENT_ROLES.map((role) => {
						const config = this.settingsManager.getRoleConfig(role);
						return { role, model: config?.model, thinkingLevel: config?.thinkingLevel };
					}),
				),
			);
			return true;
		}

		const { role, action } = parsed;
		if (action.kind === "reset") {
			this.settingsManager.clearRoleConfig(role);
			this.printRolesText(`${role}: reset to inherit model and thinking level`);
			return true;
		}

		if (action.kind === "show") {
			this.editRoleModel(role);
			return true;
		}

		if (action.kind === "thinking") {
			if (action.value === "inherit") {
				this.settingsManager.clearRoleField(role, "thinkingLevel");
			} else {
				this.settingsManager.setRoleConfig(role, { thinkingLevel: action.value as ThinkingLevel });
			}
			const config = this.settingsManager.getRoleConfig(role);
			this.printRolesText(formatRoleRow(role, config?.model, config?.thinkingLevel));
			return true;
		}

		if (action.value === "inherit") {
			this.settingsManager.clearRoleField(role, "model");
			const config = this.settingsManager.getRoleConfig(role);
			this.printRolesText(formatRoleRow(role, config?.model, config?.thinkingLevel));
			return true;
		}

		const model = findExactModelReferenceMatch(action.value, this.session.modelRuntime.getAvailableSnapshot());
		if (!model) {
			this.showError(`Unknown model: ${action.value}. Use /roles to pick from the list.`);
			return true;
		}
		this.settingsManager.setRoleConfig(role, { model: `${model.provider}/${model.id}` });
		if (!this.session.modelRuntime.hasConfiguredAuth(model.provider)) {
			this.showWarning(`No credentials configured for provider "${model.provider}".`);
		}
		const config = this.settingsManager.getRoleConfig(role);
		this.printRolesText(formatRoleRow(role, config?.model, config?.thinkingLevel));
		return true;
	}

	private editRoleModel(role: AgentRole): void {
		this.showSelector((done) => {
			const snapshot = this.session.modelRuntime.getAvailableSnapshot();
			const config = this.settingsManager.getRoleConfig(role);
			const currentModel = config?.model ? findExactModelReferenceMatch(config.model, snapshot) : undefined;
			const selector = new ModelSelectorComponent(
				this.ui,
				currentModel ?? this.session.model,
				this.session.modelRuntime,
				this.session.scopedModels,
				(model) => {
					this.settingsManager.setRoleConfig(role, { model: `${model.provider}/${model.id}` });
					done();
					this.editRoleThinking(role);
				},
				() => {
					done();
					this.printRolesText("Cancelled; nothing changed.");
				},
				undefined,
				undefined,
				undefined,
				{
					inheritLabel: t("roles.inherit"),
					onSelectInherit: () => {
						this.settingsManager.clearRoleField(role, "model");
						done();
						this.editRoleThinking(role);
					},
				},
			);
			return { component: selector, focus: selector, dispose: () => selector.dispose() };
		});
	}

	private editRoleThinking(role: AgentRole): void {
		this.showSelector((done) => {
			const config = this.settingsManager.getRoleConfig(role);
			const currentLevel = config?.thinkingLevel ?? this.session.thinkingLevel ?? DEFAULT_THINKING_LEVEL;
			const selector = new ThinkingSelectorComponent(
				currentLevel,
				this.session.getAvailableThinkingLevels(),
				(level) => {
					this.settingsManager.setRoleConfig(role, { thinkingLevel: level });
					done();
					const updated = this.settingsManager.getRoleConfig(role);
					this.printRolesText(formatRoleRow(role, updated?.model, updated?.thinkingLevel));
				},
				() => {
					done();
				},
				undefined,
				undefined,
				{
					inheritLabel: t("roles.inherit"),
					onSelectInherit: () => {
						this.settingsManager.clearRoleField(role, "thinkingLevel");
						done();
						const updated = this.settingsManager.getRoleConfig(role);
						this.printRolesText(formatRoleRow(role, updated?.model, updated?.thinkingLevel));
					},
				},
			);
			return { component: selector, focus: selector };
		});
	}

	private showRolesFlow(): void {
		this.showSelector((done) => {
			const options: SelectItem[] = AGENT_ROLES.map((role) => ({
				value: role,
				label: role,
				description: describeRoleConfig(this.settingsManager.getRoleConfig(role)),
			}));
			const submenu = new SelectSubmenu(
				t("roles.flow.title"),
				"",
				options,
				"",
				(value) => {
					this.showRolesFlowModel(value as AgentRole);
				},
				() => {
					done();
				},
			);
			return { component: submenu, focus: submenu };
		});
	}

	private showRolesFlowModel(role: AgentRole): void {
		this.showSelector((done) => {
			const config = this.settingsManager.getRoleConfig(role);
			const models = this.session.modelRuntime.getAvailableSnapshot();
			const options: SelectItem[] = [
				{ value: INHERIT_VALUE, label: t("roles.inherit") },
				...models.map((model) => ({
					value: `${model.provider}/${model.id}`,
					label: `${model.provider}/${model.id}`,
					description: getDistinctModelName({ id: model.id, name: model.name }),
				})),
			];
			const submenu = new SelectSubmenu(
				t("roles.flow.model"),
				"",
				options,
				config?.model ?? INHERIT_VALUE,
				(value) => {
					done();
					if (value === INHERIT_VALUE) {
						this.settingsManager.clearRoleField(role, "model");
					} else {
						this.settingsManager.setRoleConfig(role, {
							...this.settingsManager.getRoleConfig(role),
							model: value,
						});
					}
					this.showRolesFlowThinking(role);
				},
				() => {
					done();
					this.showRolesFlow();
				},
				undefined,
				{ searchable: true },
			);
			return { component: submenu, focus: submenu };
		});
	}

	private showRolesFlowThinking(role: AgentRole): void {
		this.showSelector((done) => {
			const config = this.settingsManager.getRoleConfig(role);
			const levels = this.session.getAvailableThinkingLevels();
			const options: SelectItem[] = [
				{ value: INHERIT_VALUE, label: t("roles.inherit") },
				...levels.map((level) => ({ value: level, label: level })),
			];
			const submenu = new SelectSubmenu(
				t("roles.flow.thinking"),
				"",
				options,
				config?.thinkingLevel ?? INHERIT_VALUE,
				(value) => {
					done();
					if (value === INHERIT_VALUE) {
						this.settingsManager.clearRoleField(role, "thinkingLevel");
					} else {
						this.settingsManager.setRoleConfig(role, {
							...this.settingsManager.getRoleConfig(role),
							thinkingLevel: value as ThinkingLevel,
						});
					}
				},
				() => {
					done();
				},
			);
			return { component: submenu, focus: submenu };
		});
	}

	private async handleModelCommand(searchTerm?: string): Promise<void> {
		if (!searchTerm) {
			this.showModelSelector();
			return;
		}

		const model = await this.findExactModelMatch(searchTerm);
		if (model) {
			try {
				await this.session.setModel(model, { persist: true });
				this.footer.invalidate();
				this.updateEditorBorderColor();
				this.showStatus(t("status.defaultModel", { model: `${model.provider}/${model.id}` }));
				void this.maybeWarnAboutAnthropicSubscriptionAuth(model);
			} catch (error) {
				this.showError(error instanceof Error ? error.message : String(error));
			}
			return;
		}

		this.showModelSelector(searchTerm);
	}

	private async findExactModelMatch(searchTerm: string): Promise<Model<any> | undefined> {
		const cachedModels =
			this.session.scopedModels.length > 0
				? this.session.scopedModels.map((scoped) => scoped.model)
				: [...this.session.modelRuntime.getAvailableSnapshot()];
		const cachedMatch = findExactModelReferenceMatch(searchTerm, cachedModels);
		if (cachedMatch || this.session.scopedModels.length > 0) return cachedMatch;

		this.showStatus(t("status.refreshingModelCatalogs"));
		const controller = new AbortController();
		let timedOut = false;
		const timeout = setTimeout(() => {
			timedOut = true;
			controller.abort();
		}, 15_000);
		try {
			const result = await refreshModelCatalogs(this.session.modelRuntime, controller.signal);
			if (result.aborted && timedOut) {
				this.showWarning(t("warning.refreshTimeoutSearching"));
			} else if (result.errors.size > 0) {
				this.showWarning(t("warning.refreshErrorsSearching", { providers: [...result.errors.keys()].join(", ") }));
			}
		} catch (error) {
			this.showWarning(
				timedOut
					? t("warning.refreshTimeoutSearching")
					: t("warning.refreshFailedSearching", {
							error: error instanceof Error ? error.message : String(error),
						}),
			);
		} finally {
			clearTimeout(timeout);
		}
		return findExactModelReferenceMatch(searchTerm, [...this.session.modelRuntime.getAvailableSnapshot()]);
	}

	/** Update the footer's available provider count from the current snapshot without refreshing catalogs. */
	private updateAvailableProviderCount(): void {
		const models =
			this.session.scopedModels.length > 0
				? this.session.scopedModels.map((scoped) => scoped.model)
				: this.session.modelRuntime.getAvailableSnapshot();
		const uniqueProviders = new Set(models.map((model) => model.provider));
		this.footerDataProvider.setAvailableProviderCount(uniqueProviders.size);
	}

	private async maybeWarnAboutAnthropicSubscriptionAuth(
		model: Model<any> | undefined = this.session.model,
	): Promise<void> {
		if (this.settingsManager.getWarnings().anthropicExtraUsage === false) {
			return;
		}
		if (this.anthropicSubscriptionWarningShown) {
			return;
		}
		if (!model || model.provider !== "anthropic") {
			return;
		}

		try {
			if ((await this.session.modelRuntime.checkAuth("anthropic"))?.type === "oauth") {
				this.anthropicSubscriptionWarningShown = true;
				this.showWarning(t("warning.anthropicSubscriptionAuth"));
				return;
			}
			const apiKey = (await this.session.modelRuntime.getAuth(model.provider))?.auth.apiKey;
			if (!isAnthropicSubscriptionAuthKey(apiKey)) {
				return;
			}
			this.anthropicSubscriptionWarningShown = true;
			this.showWarning(t("warning.anthropicSubscriptionAuth"));
		} catch {
			// Ignore auth lookup failures for warning-only checks.
		}
	}

	private maybeSaveImplicitProjectTrustAfterReload(): boolean {
		const cwd = this.sessionManager.getCwd();
		if (this.autoTrustOnReloadCwd !== cwd) {
			return false;
		}
		if (!this.settingsManager.isProjectTrusted() || !hasTrustRequiringProjectResources(cwd)) {
			return false;
		}

		const trustStore = new ProjectTrustStore(this.runtimeHost.services.agentDir);
		try {
			if (trustStore.get(cwd) !== null) {
				this.autoTrustOnReloadCwd = undefined;
				return false;
			}
			trustStore.set(cwd, true);
			this.autoTrustOnReloadCwd = undefined;
			return true;
		} catch (error) {
			this.showWarning(
				`Could not save project trust after reload: ${error instanceof Error ? error.message : String(error)}`,
			);
			return false;
		}
	}

	private showTrustSelector(): void {
		const cwd = this.sessionManager.getCwd();
		const trustStore = new ProjectTrustStore(this.runtimeHost.services.agentDir);
		const savedDecision = trustStore.getEntry(cwd);
		this.showSelector((done) => {
			const selector = new TrustSelectorComponent({
				cwd,
				savedDecision,
				projectTrusted: this.settingsManager.isProjectTrusted(),
				onSelect: (selection) => {
					trustStore.setMany(selection.updates);
					done();
					this.showStatus(
						t("status.trustSaved", {
							state: selection.trusted ? t("status.trusted") : t("status.untrusted"),
							app: APP_NAME,
						}),
					);
				},
				onCancel: () => {
					done();
					this.ui.requestRender();
				},
			});
			return { component: selector, focus: selector };
		});
	}

	private showModelSelector(initialSearchInput?: string): void {
		this.showSelector((done) => {
			const selectModel = async (model: Model<any>, persist: boolean) => {
				try {
					await this.session.setModel(model, { persist });
					this.updateAvailableProviderCount();
					this.footer.invalidate();
					this.updateEditorBorderColor();
					done();
					this.showStatus(
						persist
							? t("status.defaultModel", { model: `${model.provider}/${model.id}` })
							: t("status.model", { model: model.id }),
					);
					void this.maybeWarnAboutAnthropicSubscriptionAuth(model);
				} catch (error) {
					done();
					this.showError(error instanceof Error ? error.message : String(error));
				}
			};
			const defaultProvider = this.settingsManager.getDefaultProvider();
			const defaultModel = this.settingsManager.getDefaultModel();
			const selector = new ModelSelectorComponent(
				this.ui,
				this.session.model,
				this.session.modelRuntime,
				this.session.scopedModels,
				(model) => selectModel(model, true),
				() => {
					done();
					this.ui.requestRender();
				},
				initialSearchInput,
				(model) => selectModel(model, true),
				defaultProvider && defaultModel ? { provider: defaultProvider, id: defaultModel } : undefined,
			);
			return { component: selector, focus: selector, dispose: () => selector.dispose() };
		});
	}

	private showModelsSelector(): void {
		let availableModels = [...this.session.modelRuntime.getAvailableSnapshot()];
		let availableModelIds = new Set(availableModels.map((model) => `${model.provider}/${model.id}`));
		const configuredPatterns = this.settingsManager.getEnabledModels();
		const sessionScopedModels = this.session.scopedModels;
		const configuredEnabledIds = (models: readonly Model<any>[]): string[] | null => {
			if (!configuredPatterns?.length) return null;
			const resolved = resolveModelScopeFromModels(configuredPatterns, models);
			const ids = resolved.scopedModels.map((scoped) => `${scoped.model.provider}/${scoped.model.id}`);
			for (const diagnostic of resolved.diagnostics) {
				if (diagnostic.code === "no-match" && !ids.includes(diagnostic.pattern)) ids.push(diagnostic.pattern);
			}
			return ids;
		};

		let currentEnabledIds =
			sessionScopedModels.length > 0
				? sessionScopedModels.map((scoped) => `${scoped.model.provider}/${scoped.model.id}`)
				: configuredEnabledIds(availableModels);
		let selectionChanged = false;

		const updateSessionModels = (enabledIds: string[] | null): void => {
			currentEnabledIds = enabledIds === null ? null : [...enabledIds];
			const hasEnabledAvailableModel = enabledIds?.some((id) => availableModelIds.has(id)) ?? false;
			const allAvailableModelsEnabled =
				enabledIds !== null && [...availableModelIds].every((id) => enabledIds.includes(id));
			if (enabledIds && hasEnabledAvailableModel && !allAvailableModelsEnabled) {
				const newScopedModels = resolveModelScopeFromModels(enabledIds, availableModels).scopedModels;
				this.session.setScopedModels(
					newScopedModels.map((scoped) => ({
						model: scoped.model,
						thinkingLevel: scoped.thinkingLevel,
					})),
				);
			} else {
				this.session.setScopedModels([]);
			}
			this.updateAvailableProviderCount();
			this.ui.requestRender();
		};

		this.showSelector((done) => {
			let disposed = false;
			let timedOut = false;
			const controller = new AbortController();
			const timeout = setTimeout(() => {
				timedOut = true;
				controller.abort();
			}, 15_000);
			const selector = new ScopedModelsSelectorComponent(
				{
					allModels: availableModels,
					enabledModelIds: currentEnabledIds,
					refreshStatus: t("status.refreshingModelCatalogs"),
				},
				{
					onChange: (enabledIds) => {
						selectionChanged = true;
						updateSessionModels(enabledIds);
					},
					onPersist: (enabledIds) => {
						const allEnabled =
							enabledIds !== null &&
							enabledIds.length === availableModels.length &&
							enabledIds.every((id) => availableModelIds.has(id));
						const newPatterns = enabledIds === null || allEnabled ? undefined : enabledIds;
						this.settingsManager.setEnabledModels(newPatterns ? [...newPatterns] : undefined);
						this.showStatus(t("status.modelSelectionSaved"));
					},
					onCancel: () => {
						done();
						this.ui.requestRender();
					},
				},
			);
			void refreshModelCatalogs(this.session.modelRuntime, controller.signal)
				.then((result) => {
					if (disposed) return;
					availableModels = [...this.session.modelRuntime.getAvailableSnapshot()];
					availableModelIds = new Set(availableModels.map((model) => `${model.provider}/${model.id}`));
					if (!selectionChanged && sessionScopedModels.length === 0) {
						currentEnabledIds = configuredEnabledIds(availableModels);
						selector.updateModels(availableModels, currentEnabledIds);
					} else {
						selector.updateModels(availableModels);
					}
					if (currentEnabledIds !== null) updateSessionModels(currentEnabledIds);
					if (result.aborted && timedOut) {
						selector.setRefreshStatus(t("warning.refreshTimeoutShowing"), "warning");
					} else if (result.errors.size > 0) {
						selector.setRefreshStatus(
							t("warning.refreshErrorsShowing", { providers: [...result.errors.keys()].join(", ") }),
							"warning",
						);
					} else {
						selector.setRefreshStatus(t("status.modelCatalogsRefreshed"), "success");
					}
					this.ui.requestRender();
				})
				.catch((error: unknown) => {
					if (disposed) return;
					selector.setRefreshStatus(
						timedOut
							? t("warning.refreshTimeoutShowing")
							: t("warning.refreshFailedShowing", {
									error: error instanceof Error ? error.message : String(error),
								}),
						"warning",
					);
					this.ui.requestRender();
				})
				.finally(() => clearTimeout(timeout));
			return {
				component: selector,
				focus: selector,
				dispose: () => {
					disposed = true;
					clearTimeout(timeout);
					controller.abort();
				},
			};
		});
	}

	private showUserMessageSelector(): void {
		const userMessages = this.session.getUserMessagesForForking();

		if (userMessages.length === 0) {
			this.showStatus(t("status.noMessagesToFork"));
			return;
		}

		const initialSelectedId = userMessages[userMessages.length - 1]?.entryId;

		this.showSelector((done) => {
			const selector = new UserMessageSelectorComponent(
				userMessages.map((m) => ({ id: m.entryId, text: m.text })),
				async (entryId) => {
					done();
					try {
						const result = await this.runtimeHost.fork(entryId);
						if (result.cancelled) {
							this.ui.requestRender();
							return;
						}

						this.editor.setText(result.selectedText ?? "");
						this.showStatus(t("status.forked"));
					} catch (error: unknown) {
						this.showError(error instanceof Error ? error.message : String(error));
					}
				},
				() => {
					done();
					this.ui.requestRender();
				},
				initialSelectedId,
			);
			return { component: selector, focus: selector.getMessageList() };
		});
	}

	private async handleCloneCommand(): Promise<void> {
		const leafId = this.sessionManager.getLeafId();
		if (!leafId) {
			this.showStatus(t("status.nothingToClone"));
			return;
		}

		try {
			const result = await this.runtimeHost.fork(leafId, { position: "at" });
			if (result.cancelled) {
				this.ui.requestRender();
				return;
			}

			this.editor.setText("");
			this.showStatus(t("status.cloned"));
		} catch (error: unknown) {
			this.showError(error instanceof Error ? error.message : String(error));
		}
	}

	private showTreeSelector(initialSelectedId?: string): void {
		const tree = this.sessionManager.getTree();
		const realLeafId = this.sessionManager.getLeafId();
		const initialFilterMode = this.settingsManager.getTreeFilterMode();

		if (tree.length === 0) {
			this.showStatus(t("status.noEntriesInSession"));
			return;
		}

		this.showSelector((done) => {
			const selector = new TreeSelectorComponent(
				tree,
				realLeafId,
				this.ui.terminal.rows,
				async (entryId) => {
					// Selecting the current leaf is a no-op (already there)
					if (entryId === this.sessionManager.getLeafId()) {
						done();
						this.showStatus(t("status.alreadyAtPoint"));
						return;
					}

					// Ask about summarization
					done(); // Close selector first

					// Loop until user makes a complete choice or cancels to tree
					let wantsSummary = false;
					let customInstructions: string | undefined;

					// Check if we should skip the prompt (user preference to always default to no summary)
					if (!this.settingsManager.getBranchSummarySkipPrompt()) {
						const noSummary = t("dialog.noSummary");
						const summarizeCustom = t("dialog.summarizeCustom");
						while (true) {
							const summaryChoice = await this.showExtensionSelector(t("dialog.summarizeBranch"), [
								noSummary,
								t("dialog.summarize"),
								summarizeCustom,
							]);

							if (summaryChoice === undefined) {
								// User pressed escape - re-show tree selector with same selection
								this.showTreeSelector(entryId);
								return;
							}

							wantsSummary = summaryChoice !== noSummary;

							if (summaryChoice === summarizeCustom) {
								customInstructions = await this.showExtensionEditor(t("dialog.customInstructions"));
								if (customInstructions === undefined) {
									// User cancelled - loop back to summary selector
									continue;
								}
							}

							// User made a complete choice
							break;
						}
					}

					// The user committed to navigating: stop the active response first.
					if (this.session.isStreaming) {
						this.restoreQueuedMessagesToEditor();
						await this.session.abort();
					}

					// Recheck after the dialogs and streaming abort, before replacing another operation's UI.
					if (this.session.isCompacting) {
						this.showError(t("warning.waitForCompactionNavigate"));
						return;
					}

					// Set up escape handler and status indicator if summarizing
					let showingSummaryIndicator = false;
					const originalOnEscape = this.defaultEditor.onEscape;

					if (wantsSummary) {
						this.defaultEditor.onEscape = () => {
							this.session.abortBranchSummary();
						};
						this.chatContainer.addChild(new Spacer(1));
						this.showStatusIndicator(new BranchSummaryStatusIndicator(this.ui));
						showingSummaryIndicator = true;
						this.ui.requestRender();
					}

					try {
						const result = await this.session.navigateTree(entryId, {
							summarize: wantsSummary,
							customInstructions,
						});

						if (result.aborted) {
							// Summarization aborted - re-show tree selector with same selection
							this.showStatus(t("status.branchSummaryCancelled"));
							this.showTreeSelector(entryId);
							return;
						}
						if (result.cancelled) {
							this.showStatus(t("status.navigationCancelled"));
							return;
						}

						// Update UI
						this.chatContainer.clear();
						this.renderInitialMessages();
						if (result.editorText && !this.editor.getText().trim()) {
							this.editor.setText(result.editorText);
						}
						this.showStatus(t("status.navigated"));
						void this.flushCompactionQueue({ willRetry: false });
					} catch (error) {
						this.showError(error instanceof Error ? error.message : String(error));
					} finally {
						if (showingSummaryIndicator) {
							this.clearStatusIndicator("branchSummary");
						}
						this.defaultEditor.onEscape = originalOnEscape;
					}
				},
				() => {
					done();
					this.ui.requestRender();
				},
				(entryId, label) => {
					this.sessionManager.appendLabelChange(entryId, label);
					this.ui.requestRender();
				},
				initialSelectedId,
				initialFilterMode,
			);
			selector.onCopy = async (text) => {
				if (!text) {
					this.showError(t("status.noTextToCopy"));
					return;
				}
				try {
					await copyToClipboard(text);
					this.showStatus(t("status.copiedSelected"));
				} catch (error) {
					this.showError(error instanceof Error ? error.message : String(error));
				}
			};
			return { component: selector, focus: selector };
		});
	}

	private showSessionSelector(): void {
		this.showSelector((done) => {
			const selector = new SessionSelectorComponent(
				(onProgress, signal) =>
					SessionManager.list(
						this.sessionManager.getCwd(),
						this.sessionManager.getSessionDir(),
						onProgress,
						signal,
					),
				(onProgress, signal) =>
					this.sessionManager.usesDefaultSessionDir()
						? SessionManager.listAll(onProgress, signal)
						: SessionManager.listAll(this.sessionManager.getSessionDir(), onProgress, signal),
				async (sessionPath) => {
					done();
					await this.handleResumeSession(sessionPath);
				},
				() => {
					done();
					this.ui.requestRender();
				},
				() => {
					void this.shutdown();
				},
				() => this.ui.requestRender(),
				{
					renameSession: async (sessionFilePath: string, nextName: string | undefined) => {
						const next = (nextName ?? "").trim();
						if (!next) return;
						const mgr = SessionManager.open(sessionFilePath);
						mgr.appendSessionInfo(next);
					},
					showRenameHint: true,
					keybindings: this.keybindings,
				},

				this.sessionManager.getSessionFile(),
			);
			return { component: selector, focus: selector };
		});
	}

	private async handleResumeSession(
		sessionPath: string,
		options?: Parameters<ExtensionCommandContext["switchSession"]>[1],
	): Promise<{ cancelled: boolean }> {
		try {
			this.showStatusIndicator(new WorkingStatusIndicator(this.ui, t("status.resumingSession")));
			this.ui.requestRender();
			let result: { cancelled: boolean };
			try {
				result = await this.runtimeHost.switchSession(sessionPath, {
					withSession: options?.withSession,
					projectTrustContextFactory: (cwd) => this.createProjectTrustContext(cwd),
				});
			} finally {
				this.clearStatusIndicator();
			}
			if (result.cancelled) {
				return result;
			}
			this.showStatus(t("status.resumedSession"));
			return result;
		} catch (error: unknown) {
			if (error instanceof MissingSessionCwdError) {
				const selectedCwd = await this.promptForMissingSessionCwd(error);
				if (!selectedCwd) {
					this.showStatus(t("status.resumeCancelled"));
					return { cancelled: true };
				}
				this.showStatusIndicator(new WorkingStatusIndicator(this.ui, t("status.resumingSession")));
				this.ui.requestRender();
				let result: { cancelled: boolean };
				try {
					result = await this.runtimeHost.switchSession(sessionPath, {
						cwdOverride: selectedCwd,
						withSession: options?.withSession,
						projectTrustContextFactory: (cwd) => this.createProjectTrustContext(cwd),
					});
				} finally {
					this.clearStatusIndicator();
				}
				if (result.cancelled) {
					return result;
				}
				this.showStatus(t("status.resumedInCwd"));
				return result;
			}
			return this.handleFatalRuntimeError(t("error.resumeSession"), error);
		}
	}

	private getLoginProviderOptions(authType?: "oauth" | "api_key"): AuthSelectorProvider[] {
		const options: AuthSelectorProvider[] = [];
		for (const provider of this.session.modelRuntime.getProviders()) {
			const authStatus = this.session.modelRuntime.getProviderAuthStatus(provider.id);
			const status = authStatus.configured
				? {
						type: this.session.modelRuntime.isUsingOAuth(provider.id) ? ("oauth" as const) : ("api_key" as const),
						source: authStatus.label ?? authStatus.source,
					}
				: undefined;
			const subscription = provider.auth.oauth?.isSubscription === true;
			if ((!authType || authType === "oauth") && provider.auth.oauth) {
				options.push({
					id: provider.id,
					name: provider.name,
					authType: "oauth",
					method: provider.auth.oauth,
					status,
					subscription,
				});
			}
			if ((!authType || authType === "api_key") && provider.auth.apiKey) {
				options.push({
					id: provider.id,
					name: provider.name,
					authType: "api_key",
					method: provider.auth.apiKey,
					status,
					subscription,
				});
			}
		}
		return options.sort((a, b) => a.name.localeCompare(b.name));
	}

	private async getLogoutProviderOptions(): Promise<AuthSelectorProvider[]> {
		return (await this.session.modelRuntime.listCredentials({ signal: AbortSignal.timeout(15_000) }))
			.map(({ providerId, type }) => {
				const provider = this.session.modelRuntime.getProvider(providerId);
				return {
					id: providerId,
					name: provider?.name ?? providerId,
					authType: type,
					status: { type, source: "stored credential" },
					subscription: provider?.auth.oauth?.isSubscription === true,
				};
			})
			.sort((a, b) => a.name.localeCompare(b.name));
	}

	private findLoginProviderOptions(providerRef: string): AuthSelectorProvider[] {
		const normalizedProviderRef = providerRef.trim().toLowerCase();
		if (!normalizedProviderRef) {
			return [];
		}

		return this.getLoginProviderOptions().filter(
			(provider) =>
				provider.id.toLowerCase() === normalizedProviderRef ||
				provider.name.toLowerCase() === normalizedProviderRef,
		);
	}

	private async handleLoginCommand(providerRef?: string): Promise<void> {
		if (!providerRef) {
			this.showLoginAuthTypeSelector();
			return;
		}

		const providerOptions = this.findLoginProviderOptions(providerRef);
		if (providerOptions.length === 1) {
			await this.startProviderLogin(providerOptions[0]!);
			return;
		}

		if (providerOptions.length > 1) {
			const providerIds = new Set(providerOptions.map((provider) => provider.id));
			if (providerIds.size === 1) {
				this.showLoginAuthTypeSelector(providerOptions);
				return;
			}
		}

		this.showLoginProviderSelector(undefined, providerRef);
	}

	/** `onBack` reopens the selector the login was started from when the user cancels it. */
	private async startProviderLogin(providerOption: AuthSelectorProvider, onBack?: () => void): Promise<void> {
		if (providerOption.authType === "oauth") {
			await this.showLoginDialog(providerOption.id, providerOption.name, onBack);
		} else if (providerOption.method?.login) {
			await this.showApiKeyLoginDialog(providerOption.id, providerOption.name, onBack);
		} else {
			this.showAmbientAuthDialog(providerOption, onBack);
		}
	}

	private showLoginAuthTypeSelector(providerOptions?: AuthSelectorProvider[]): void {
		// The top-level selector offers Radius directly, as its last option.
		const radiusOption = providerOptions
			? undefined
			: this.getLoginProviderOptions("oauth").find((provider) => provider.id === RADIUS_PROVIDER_ID);
		const radiusText = radiusOption ? t("auth.signInWith", { provider: radiusOption.name }) : undefined;
		const radiusLabel = radiusOption ? `${radiusText}${formatAuthSelectorProviderStatus(radiusOption)}` : undefined;
		const oauthProvider = providerOptions?.find((provider) => provider.authType === "oauth");
		const oauthLoginLabel =
			oauthProvider?.method && "loginLabel" in oauthProvider.method ? oauthProvider.method.loginLabel : undefined;
		const subscriptionLabel = oauthLoginLabel ?? t("auth.signInWithAccount");
		const apiKeyLabel = t("auth.signInWithApiKey");
		const availableAuthTypes = providerOptions
			? new Set(providerOptions.map((provider) => provider.authType))
			: new Set<AuthSelectorProvider["authType"]>(["oauth", "api_key"]);
		const options: string[] = [];
		if (availableAuthTypes.has("oauth")) {
			options.push(subscriptionLabel);
		}
		if (availableAuthTypes.has("api_key")) {
			options.push(apiKeyLabel);
		}
		if (radiusLabel) options.push(radiusLabel);

		if (options.length === 0) {
			this.showStatus(t("auth.noLoginMethods"));
			return;
		}

		if (providerOptions && options.length === 1) {
			const providerOption = providerOptions[0];
			if (providerOption) {
				void this.startProviderLogin(providerOption);
			}
			return;
		}

		const title = providerOptions?.[0]
			? t("auth.selectMethodFor", { provider: providerOptions[0].name })
			: t("auth.selectMethod");
		this.showSelector((done) => {
			const onSelect = (option: string) => {
				done();
				if (radiusOption && option === radiusLabel) {
					void this.startProviderLogin(radiusOption, () => this.showLoginAuthTypeSelector());
					return;
				}
				const authType = option === subscriptionLabel ? "oauth" : "api_key";
				if (providerOptions) {
					const providerOption = providerOptions.find((provider) => provider.authType === authType);
					if (providerOption) {
						void this.startProviderLogin(providerOption, () => this.showLoginAuthTypeSelector(providerOptions));
					}
					return;
				}
				this.showLoginProviderSelector(authType);
			};
			const onCancel = () => {
				done();
				this.ui.requestRender();
			};
			const selector =
				radiusLabel && radiusText
					? createLoginMenuSelector(
							this.ui,
							title,
							options,
							{ label: radiusLabel, text: radiusText },
							onSelect,
							onCancel,
						)
					: new ExtensionSelectorComponent(title, options, onSelect, onCancel);
			return { component: selector, focus: selector, dispose: () => selector.dispose() };
		});
	}

	private showLoginProviderSelector(authType?: AuthSelectorProvider["authType"], initialSearchInput?: string): void {
		const providerOptions = this.getLoginProviderOptions(authType);
		if (providerOptions.length === 0) {
			const message =
				authType === "oauth"
					? t("auth.noAccountProviders")
					: authType === "api_key"
						? t("auth.noApiKeyProviders")
						: t("auth.noLoginProviders");
			this.showStatus(message);
			return;
		}

		this.showSelector((done) => {
			const selector = new OAuthSelectorComponent(
				"login",
				providerOptions,
				async (providerId, selectedAuthType) => {
					done();

					const providerOption = providerOptions.find(
						(provider) => provider.id === providerId && provider.authType === selectedAuthType,
					);
					if (!providerOption) {
						return;
					}

					await this.startProviderLogin(providerOption, () =>
						this.showLoginProviderSelector(authType, initialSearchInput),
					);
				},
				() => {
					done();
					if (authType) {
						this.showLoginAuthTypeSelector();
					} else {
						this.ui.requestRender();
					}
				},
				initialSearchInput,
			);
			return { component: selector, focus: selector };
		});
	}

	private async showOAuthSelector(mode: "login" | "logout"): Promise<void> {
		if (mode === "login") {
			this.showLoginAuthTypeSelector();
			return;
		}

		let providerOptions: AuthSelectorProvider[];
		try {
			providerOptions = await this.getLogoutProviderOptions();
		} catch (error) {
			this.showError(
				t("auth.couldNotReadCredentials", {
					error: error instanceof Error ? error.message : String(error),
				}),
			);
			return;
		}
		if (providerOptions.length === 0) {
			this.showStatus(t("auth.noStoredCredentials"));
			return;
		}

		this.showSelector((done) => {
			const selector = new OAuthSelectorComponent(
				mode,
				providerOptions,
				async (providerId: string) => {
					done();

					const providerOption = providerOptions.find((provider) => provider.id === providerId);
					if (!providerOption) {
						return;
					}

					try {
						await this.session.modelRuntime.logout(providerOption.id, {
							signal: AbortSignal.timeout(15_000),
						});
						await this.updateAvailableProviderCount();
						const message =
							providerOption.authType === "oauth"
								? t("auth.loggedOut", { provider: providerOption.name })
								: t("auth.removedApiKey", { provider: providerOption.name });
						this.showStatus(message);
					} catch (error: unknown) {
						const message = error instanceof Error ? error.message : String(error);
						this.showError(
							error instanceof CredentialSynchronizationError
								? t("auth.credentialsSyncRemoved", {
										provider: providerOption.name,
										error: message,
									})
								: t("auth.logoutFailed", { error: message }),
						);
					}
				},
				() => {
					done();
					this.ui.requestRender();
				},
			);
			return { component: selector, focus: selector };
		});
	}

	private async completeProviderAuthentication(
		providerId: string,
		providerName: string,
		authType: "oauth" | "api_key",
		previousModel: Model<any> | undefined,
	): Promise<void> {
		const actionLabel =
			authType === "oauth"
				? t("auth.loggedInTo", { provider: providerName })
				: t("auth.savedApiKey", { provider: providerName });

		const session = this.session;
		// Dynamic catalogs may be empty until the first authenticated network refresh.
		const deferSelection =
			isUnknownModel(previousModel) &&
			hasDefaultModelProvider(providerId) &&
			!session.modelRuntime
				.getAvailableSnapshot()
				.some((model) => model.provider === providerId && model.id === defaultModelPerProvider[providerId]);
		const finishAuthentication = async () => {
			let selectedModel: Model<any> | undefined;
			let selectionError: string | undefined;
			if (isUnknownModel(previousModel)) {
				const availableModels = this.session.modelRuntime.getAvailableSnapshot();
				const providerModels = availableModels.filter((model) => model.provider === providerId);
				// Matches LLAMA_PROVIDER_ID from extensions/llama/provider.ts; kept inline to avoid coupling interactive mode to the built-in extension.
				if (providerId === "llama.cpp") {
					selectionError = llamaCppPostLoginGuidance(actionLabel, providerModels.length);
				} else if (!hasDefaultModelProvider(providerId)) {
					selectionError = t("auth.noDefaultModel", { action: actionLabel, provider: providerId });
				} else if (providerModels.length === 0) {
					selectionError = t("auth.noProviderModels", { action: actionLabel });
				} else {
					const defaultModelId = defaultModelPerProvider[providerId];
					// Radius catalogs vary by account; prefer balanced, then use catalog order.
					selectedModel =
						providerModels.find((model) => model.id === defaultModelId) ??
						(providerId === "radius" ? providerModels[0] : undefined);
					if (!selectedModel) {
						selectionError = t("auth.defaultModelUnavailable", {
							action: actionLabel,
							model: String(defaultModelId),
						});
					} else {
						try {
							await this.session.setModel(selectedModel, { persist: true });
						} catch (error: unknown) {
							selectedModel = undefined;
							const errorMessage = error instanceof Error ? error.message : String(error);
							selectionError = t("auth.selectDefaultFailed", { action: actionLabel, error: errorMessage });
						}
					}
				}
			}

			await this.updateAvailableProviderCount();
			this.footer.invalidate();
			this.updateEditorBorderColor();
			if (selectedModel) {
				this.showStatus(
					t("auth.credentialsSavedSelected", {
						action: actionLabel,
						model: selectedModel.id,
						path: getAuthPath(),
					}),
				);
				void this.maybeWarnAboutAnthropicSubscriptionAuth(selectedModel);
			} else {
				this.showStatus(t("auth.credentialsSaved", { action: actionLabel, path: getAuthPath() }));
				if (selectionError) {
					this.showError(selectionError);
				} else {
					void this.maybeWarnAboutAnthropicSubscriptionAuth();
				}
			}
		};
		if (deferSelection) {
			this.showStatus(t("auth.credentialsSavedRefreshing", { action: actionLabel, path: getAuthPath() }));
		} else {
			await finishAuthentication();
		}

		const controller = new AbortController();
		const timeout = setTimeout(() => controller.abort(), 15_000);
		void session.modelRuntime
			.refresh({ providers: [providerId], signal: controller.signal })
			.then(async (result) => {
				if (result.aborted) {
					this.showWarning(t("auth.refreshTimedOut", { action: actionLabel }));
				} else if (result.errors.size > 0) {
					this.showWarning(t("auth.refreshErrors", { action: actionLabel }));
				}
				// Do not replace a model or session selected while the refresh was running.
				if (deferSelection && this.session === session && session.model === previousModel) {
					await finishAuthentication();
				}
				this.updateAvailableProviderCount();
				this.footer.invalidate();
				this.ui.requestRender();
			})
			.catch((error: unknown) => {
				this.showWarning(
					t("auth.refreshFailed", {
						action: actionLabel,
						error: error instanceof Error ? error.message : String(error),
					}),
				);
			})
			.finally(() => clearTimeout(timeout));
	}

	private showAmbientAuthDialog(providerOption: AuthSelectorProvider, onBack?: () => void): void {
		const restoreEditor = () => this.restoreEditorSlot();

		const dialog = new LoginDialogComponent(
			this.ui,
			providerOption.id,
			() => {
				restoreEditor();
				onBack?.();
			},
			providerOption.name,
			t("auth.providerSetup", { provider: providerOption.name }),
		);
		dialog.showInfo(
			t("auth.configuredOutside", {
				method: providerOption.method?.name ?? t("auth.authentication"),
				app: APP_NAME,
			}),
			[],
			true,
		);

		this.setEditorSlot(dialog);
	}

	private async showApiKeyLoginDialog(providerId: string, providerName: string, onBack?: () => void): Promise<void> {
		const previousModel = this.session.model;

		const dialog = new LoginDialogComponent(
			this.ui,
			providerId,
			(_success, _message) => {
				// Completion handled below
			},
			providerName,
		);

		if (providerId === "amazon-bedrock") {
			dialog.showDetails([
				theme.fg("text", t("auth.bedrockHint")),
				theme.fg("muted", t("auth.docsSee")),
				theme.fg("accent", `  ${path.join(getDocsPath(), "providers.md")}`),
			]);
		}

		this.setEditorSlot(dialog);

		const restoreEditor = () => this.restoreEditorSlot();

		try {
			await this.loginProvider(dialog, providerId, providerName, "api_key");
			restoreEditor();
			await this.completeProviderAuthentication(providerId, providerName, "api_key", previousModel);
		} catch (error: unknown) {
			restoreEditor();
			const errorMsg = error instanceof Error ? error.message : String(error);
			if (error instanceof CredentialSynchronizationError) {
				this.showError(
					t("auth.savedKeySyncFailed", {
						provider: providerName,
						error: errorMsg,
					}),
				);
			} else if (errorMsg === "Login cancelled") {
				onBack?.();
			} else {
				this.showError(t("auth.failedSaveApiKey", { provider: providerName, error: errorMsg }));
			}
		}
	}

	private showAuthSelect(
		dialog: LoginDialogComponent,
		prompt: Extract<AuthPrompt, { type: "select" }>,
		providerId: string,
	): Promise<string> {
		return new Promise((resolve, reject) => {
			const restoreDialog = () => this.setEditorSlot(dialog);
			const labels = prompt.options.map((option) => option.label);
			const selector = new ExtensionSelectorComponent(
				prompt.message,
				labels,
				(optionLabel) => {
					restoreDialog();
					const id = prompt.options.find((option) => option.label === optionLabel)?.id;
					if (id) resolve(id);
					else reject(new Error("Login cancelled"));
				},
				() => {
					restoreDialog();
					reject(new Error("Login cancelled"));
				},
				{ description: providerId === RADIUS_PROVIDER_ID ? t("auth.radiusIntro") : undefined },
			);
			this.setEditorSlot(selector);
		});
	}

	private async showAuthPrompt(dialog: LoginDialogComponent, prompt: AuthPrompt, providerId: string): Promise<string> {
		let response: Promise<string>;
		if (prompt.type === "select") {
			response = this.showAuthSelect(dialog, prompt, providerId);
		} else if (prompt.type === "manual_code") {
			response = dialog.showManualInput(prompt.message);
		} else {
			response = dialog.showPrompt(prompt.message, prompt.placeholder);
		}
		if (!prompt.signal) return response;
		if (prompt.signal.aborted) throw new Error("Login cancelled");
		const signal = prompt.signal;
		let onAbort: (() => void) | undefined;
		const aborted = new Promise<string>((_resolve, reject) => {
			onAbort = () => reject(new Error("Login cancelled"));
			signal.addEventListener("abort", onAbort, { once: true });
		});
		try {
			return await Promise.race([response, aborted]);
		} finally {
			if (onAbort) signal.removeEventListener("abort", onAbort);
		}
	}

	private notifyAuthDialog(dialog: LoginDialogComponent, event: AuthEvent): void {
		if (event.type === "auth_url") {
			dialog.showAuth(event.url, event.instructions);
		} else if (event.type === "device_code") {
			dialog.showDeviceCode(event);
			dialog.showWaiting(t("auth.waiting"));
		} else if (event.type === "info") {
			dialog.showInfo(event.message, event.links);
		} else {
			dialog.showProgress(event.message);
		}
	}

	private async loginProvider(
		dialog: LoginDialogComponent,
		providerId: string,
		providerName: string,
		method: "api_key" | "oauth",
	): Promise<void> {
		this.programStatus.setBlocked("login", { kind: "auth", message: t("auth.logInTo", { provider: providerName }) });
		try {
			await this.session.modelRuntime.login(
				providerId,
				method,
				{
					signal: dialog.signal,
					prompt: (prompt) => this.showAuthPrompt(dialog, prompt, providerId),
					notify: (event) => this.notifyAuthDialog(dialog, event),
				},
				{ getDeviceId: () => this.settingsManager.getOrCreateDeviceId() },
			);
		} finally {
			this.programStatus.setBlocked("login", undefined);
		}
	}

	private async showLoginDialog(providerId: string, providerName: string, onBack?: () => void): Promise<void> {
		const previousModel = this.session.model;
		const dialog = new LoginDialogComponent(this.ui, providerId, (_success, _message) => {}, providerName);
		this.setEditorSlot(dialog);

		const restoreEditor = () => this.restoreEditorSlot();

		try {
			await this.loginProvider(dialog, providerId, providerName, "oauth");
			restoreEditor();
			await this.completeProviderAuthentication(providerId, providerName, "oauth", previousModel);
			if (providerId === RADIUS_PROVIDER_ID) this.offerRadiusMcpServer(providerId, providerName);
		} catch (error: unknown) {
			restoreEditor();
			const errorMsg = error instanceof Error ? error.message : String(error);
			if (error instanceof CredentialSynchronizationError) {
				this.showError(
					`Logged in to ${providerName}, but local model state could not be synchronized: ${errorMsg}`,
				);
			} else if (errorMsg === "Login cancelled") {
				onBack?.();
			} else {
				this.showError(t("auth.failedLogin", { provider: providerName, error: errorMsg }));
			}
		}
	}

	/**
	 * Offer to point the Radius MCP server in the global mcp.json at the Radius login, adding the server
	 * when missing. Nothing is asked when a global server already uses this login.
	 */
	private offerRadiusMcpServer(providerId: string, providerName: string): void {
		const mcpPath = path.join(getAgentDir(), "mcp.json");
		const normalizeUrl = (url: string) => url.replace(/\/+$/u, "");
		const { servers } = loadMcpConfig({
			agentDir: getAgentDir(),
			cwd: this.sessionManager.getCwd(),
			projectTrusted: false,
		});
		const existing = servers.find(
			(server) => "url" in server.config && normalizeUrl(server.config.url) === normalizeUrl(RADIUS_MCP_URL),
		);
		if (existing && "url" in existing.config && existing.config.auth?.provider === providerId) return;

		let name = existing?.name ?? "radius";
		if (!existing && servers.some((server) => server.name === name)) name = "radius-mcp";
		const config: McpHttpServerConfig =
			existing && "url" in existing.config
				? { ...existing.config, auth: { provider: providerId } }
				: { url: RADIUS_MCP_URL, auth: { provider: providerId } };
		// `auth` replaces the MCP OAuth sign-in.
		delete config.oauth;

		this.showSelector((done) => {
			const selector = new ExtensionSelectorComponent(
				t("dialog.configureMcp", { provider: providerName, path: mcpPath }),
				[t("common.yesLabel"), t("common.noLabel")],
				(option) => {
					done();
					if (option !== t("common.yesLabel")) return;
					try {
						addMcpServerConfig(mcpPath, name, config);
					} catch (error: unknown) {
						this.showError(
							t("auth.couldNotUpdateMcp", {
								path: mcpPath,
								error: error instanceof Error ? error.message : String(error),
							}),
						);
						return;
					}
					// The MCP extension reads mcp.json when the session starts.
					void this.handleReloadCommand();
				},
				() => {
					done();
					this.ui.requestRender();
				},
			);
			return { component: selector, focus: selector };
		});
	}

	// =========================================================================
	// Command handlers
	// =========================================================================

	private async handleReloadCommand(): Promise<void> {
		if (this.session.isStreaming) {
			this.showWarning(t("warning.waitResponseBeforeReload"));
			return;
		}
		if (this.session.isCompacting) {
			this.showWarning(t("warning.waitCompactionBeforeReload"));
			return;
		}

		this.resetExtensionUI();

		const reloadBox = new Container();
		const borderColor = (s: string) => theme.fg("border", s);
		reloadBox.addChild(new DynamicBorder(borderColor));
		reloadBox.addChild(new Spacer(1));
		reloadBox.addChild(new ThemedText(() => theme.fg("muted", t("status.reloadingResources")), 1, 0));
		reloadBox.addChild(new Spacer(1));
		reloadBox.addChild(new DynamicBorder(borderColor));

		const previousEditor = this.editor;
		this.setEditorSlot(reloadBox);
		this.ui.requestRender(true);
		await new Promise((resolve) => process.nextTick(resolve));

		const dismissReloadBox = (editor: Component) => {
			this.restoreEditorSlot(editor);
		};

		let chatRestoredBeforeSessionStart = false;
		let reloadBoxDismissed = false;
		const restoreChatBeforeSessionStart = () => {
			if (chatRestoredBeforeSessionStart) {
				return;
			}
			this.hideThinkingBlock = this.settingsManager.getHideThinkingBlock();
			this.outputPad = this.settingsManager.getOutputPad();
			this.rebuildChatFromMessages();
			chatRestoredBeforeSessionStart = true;
		};

		try {
			await this.session.reload({ beforeSessionStart: restoreChatBeforeSessionStart });
			restoreChatBeforeSessionStart();
			this.orchestratorPanel?.refresh();
			this.keybindings.reload();
			const activeHeader = this.customHeader ?? this.builtInHeader;
			if (isExpandable(activeHeader)) {
				activeHeader.setExpanded(this.toolOutputExpanded);
			}
			setRegisteredThemes(this.session.resourceLoader.getThemes().themes);
			this.applyRuntimeSettings();
			this.themeController.applyFromSettings();
			this.setupAutocompleteProvider();
			const runner = this.session.extensionRunner;
			this.setupExtensionShortcuts(runner);
			this.showLoadedResources({
				force: false,
				showDiagnosticsWhenQuiet: true,
			});
			const savedImplicitProjectTrust = this.maybeSaveImplicitProjectTrustAfterReload();
			const modelsJsonError = this.session.modelRuntime.getError();
			if (modelsJsonError) {
				this.showError(t("error.modelsJson", { error: modelsJsonError }));
			}
			this.showStatus(
				savedImplicitProjectTrust ? t("status.reloadedResourcesTrust") : t("status.reloadedResources"),
			);
			dismissReloadBox(this.editor as Component);
			reloadBoxDismissed = true;
		} catch (error) {
			if (!reloadBoxDismissed) {
				dismissReloadBox(previousEditor as Component);
			}
			this.showError(t("error.reloadFailed", { error: error instanceof Error ? error.message : String(error) }));
		}
	}

	private async handleExportCommand(text: string): Promise<void> {
		const outputPath = this.getPathCommandArgument(text, "/export");

		try {
			if (outputPath?.endsWith(".jsonl")) {
				const filePath = this.session.exportToJsonl(outputPath);
				this.showStatus(t("status.sessionExported", { path: filePath }));
			} else {
				const filePath = await this.session.exportToHtml(outputPath, {
					themeName: theme.name,
				});
				this.showStatus(t("status.sessionExported", { path: filePath }));
			}
		} catch (error: unknown) {
			this.showError(
				`${t("error.exportSession")}: ${error instanceof Error ? error.message : t("common.unknownError")}`,
			);
		}
	}

	private getPathCommandArgument(text: string, command: "/export" | "/import"): string | undefined {
		if (text === command) {
			return undefined;
		}
		if (!text.startsWith(`${command} `)) {
			return undefined;
		}

		const argsString = text.slice(command.length + 1).trimStart();
		if (!argsString) {
			return undefined;
		}

		const firstChar = argsString[0];
		if (firstChar === '"' || firstChar === "'") {
			const closingQuoteIndex = argsString.indexOf(firstChar, 1);
			if (closingQuoteIndex < 0) {
				return undefined;
			}
			return argsString.slice(1, closingQuoteIndex);
		}

		const firstWhitespaceIndex = argsString.search(/\s/);
		if (firstWhitespaceIndex < 0) {
			return argsString;
		}
		return argsString.slice(0, firstWhitespaceIndex);
	}

	private async handleImportCommand(text: string): Promise<void> {
		const inputPath = this.getPathCommandArgument(text, "/import");
		if (!inputPath) {
			this.showError(t("error.importUsage"));
			return;
		}

		const confirmed = await this.showExtensionConfirm(
			t("dialog.importSession"),
			t("dialog.importSessionMessage", { path: inputPath }),
		);
		if (!confirmed) {
			this.showStatus(t("status.importCancelled"));
			return;
		}

		try {
			this.clearStatusIndicator();
			const result = await this.runtimeHost.importFromJsonl(inputPath);
			if (result.cancelled) {
				this.showStatus(t("status.importCancelled"));
				return;
			}
			this.showStatus(t("status.sessionImported", { path: inputPath }));
		} catch (error: unknown) {
			if (error instanceof MissingSessionCwdError) {
				const selectedCwd = await this.promptForMissingSessionCwd(error);
				if (!selectedCwd) {
					this.showStatus(t("status.importCancelled"));
					return;
				}
				const result = await this.runtimeHost.importFromJsonl(inputPath, selectedCwd);
				if (result.cancelled) {
					this.showStatus(t("status.importCancelled"));
					return;
				}
				this.showStatus(t("status.sessionImported", { path: inputPath }));
				return;
			}
			if (error instanceof SessionImportFileNotFoundError) {
				this.showError(`${t("error.importSession")}: ${error.message}`);
				return;
			}
			await this.handleFatalRuntimeError(t("error.importSession"), error);
		}
	}

	private async handleShareCommand(): Promise<void> {
		await shareSession({
			session: this.session,
			ui: this.ui,
			showStatus: (message) => this.showStatus(message),
			showError: (message) => this.showError(message),
			showEditorSlot: (component, focus) => this.setEditorSlot(component, focus),
			restoreEditorSlot: () => this.restoreEditorSlot(),
		});
	}

	private async handleBugCommand(hint: string | undefined): Promise<void> {
		await reportBug(
			{
				session: this.session,
				ui: this.ui,
				keybindings: this.keybindings,
				showStatus: (message) => this.showStatus(message),
				showError: (message) => this.showError(message),
				showEditorSlot: (component, focus) => this.setEditorSlot(component, focus),
				restoreEditorSlot: () => this.restoreEditorSlot(),
			},
			hint,
		);
	}

	private async handleCopyCommand(
		options: { flashConfirmation?: boolean; preferSelection?: boolean } = {},
	): Promise<void> {
		// Ctrl+X prefers whatever selection the focused pane owns; the pane copies it through its own
		// clipboard service, so the renderer never copies a selection it does not own. The renderer
		// reports the copy's outcome (success label, error message, or a generic failure) itself.
		if (options.preferSelection && this.ui instanceof TuiAltScreen && this.ui.hasFocusedSelection()) {
			await this.ui.copyActiveSelectionToClipboard();
			return;
		}

		const text = this.session.getLastAssistantText();
		if (!text) {
			this.showError(t("status.noAgentMessages"));
			return;
		}

		try {
			await copyToClipboard(text);
			if (options.flashConfirmation && this.ui instanceof TuiAltScreen) {
				this.ui.flash(t("status.copied"));
			} else {
				this.showStatus(t("status.copiedLastMessage"));
			}
		} catch (error) {
			this.showError(error instanceof Error ? error.message : String(error));
		}
	}

	private async handleGoalCommand(text: string): Promise<void> {
		const args = text.slice("/goal".length).trim();

		if (!args || args === "status") {
			const goal = this.session.getGoalState();
			this.chatContainer.addChild(new Spacer(1));
			const line = goal
				? `${statusLine(goal)}\nObjective: ${goal.objective}`
				: "No goal is set. Usage: /goal [set] <objective>";
			this.chatContainer.addChild(new ThemedText(() => theme.fg("dim", line), 1, 0));
			this.ui.requestRender();
			return;
		}

		if (args === "statusbar" || args === "statusbar on" || args === "statusbar off" || args === "statusbar toggle") {
			const value = args.split(/\s+/)[1];
			const enabled = value === "on" ? true : value === "off" ? false : !this.session.getGoalStatusBarEnabled();
			this.session.setGoalStatusBarEnabled(enabled);
			this.updateGoalStatus();
			this.showStatus(`Goal status bar ${enabled ? "enabled" : "disabled"}.`);
			return;
		}

		if (args === "clear") {
			const cleared = await this.session.clearGoal();
			this.updateGoalStatus();
			if (cleared) this.showStatus("Goal cleared.");
			else this.showWarning("No goal is set.");
			return;
		}

		if (args === "pause") {
			const paused = await this.session.pauseGoal();
			this.updateGoalStatus();
			if (paused) this.showStatus("Goal paused.");
			else this.showWarning("No active goal to pause.");
			return;
		}

		if (args === "resume") {
			const resumed = await this.session.resumeGoal();
			this.updateGoalStatus();
			if (resumed) this.showStatus("Goal resumed.");
			else this.showWarning("No paused goal to resume.");
			return;
		}

		const objective = args.startsWith("set ") ? args.slice(4).trim() : args;
		if (!objective) {
			this.showWarning("Usage: /goal [set] <objective>");
			return;
		}
		await this.session.setGoal(objective);
		this.updateGoalStatus();
	}

	private handleNameCommand(text: string): void {
		const name = text.replace(/^\/name\s*/, "").trim();
		if (!name) {
			const currentName = this.sessionManager.getSessionName();
			if (currentName) {
				this.chatContainer.addChild(new Spacer(1));
				this.chatContainer.addChild(
					new ThemedText(() => theme.fg("dim", t("status.sessionName", { name: currentName })), 1, 0),
				);
			} else {
				this.showWarning(t("warning.usageName"));
			}
			this.ui.requestRender();
			return;
		}

		this.session.setSessionName(name);
		const sessionName = this.sessionManager.getSessionName();
		if (sessionName !== name) {
			this.showWarning(
				t("warning.sessionNameNormalized", {
					from: JSON.stringify(name),
					to: JSON.stringify(sessionName),
				}),
			);
		}
		this.chatContainer.addChild(new Spacer(1));
		const displayName = sessionName ?? name;
		this.chatContainer.addChild(
			new ThemedText(() => theme.fg("dim", t("status.sessionNameSet", { name: displayName })), 1, 0),
		);
		this.ui.requestRender();
	}

	private handleSessionCommand(): void {
		const stats = this.session.getSessionStats();
		const sessionName = this.sessionManager.getSessionName();
		const entries = this.sessionManager.getEntries();
		const cacheWaste = computeCacheWaste(entries, this.session.modelRuntime);

		// Cost/token totals per provider/model actually used (e.g. OpenRouter `auto`
		// resolves to a concrete responseModel). Usage without model attribution is
		// grouped separately so the breakdown reconciles with the session total.
		const usageBreakdown = getUsageCostBreakdown(entries);

		// Snapshot the stats; the text is built on demand so it follows theme changes.
		const cacheWarmingStatus = this.session.cacheWarmingStatus;
		const cacheWarmingMode = this.settingsManager.getCacheWarmingMode();
		const model = this.session.model;
		const selectedModelKey = `${model?.provider}/${model?.id}`;
		const renderInfo = (): string => {
			let info = `${theme.bold(t("sessionInfo.title"))}\n\n`;
			if (sessionName) {
				info += `${theme.fg("dim", t("sessionInfo.name"))} ${sessionName}\n`;
			}
			info += `${theme.fg("dim", t("sessionInfo.file"))} ${stats.sessionFile ?? t("sessionInfo.inMemory")}\n`;
			info += `${theme.fg("dim", t("sessionInfo.id"))} ${stats.sessionId}\n\n`;
			info += `${theme.bold(t("sessionInfo.messages"))}\n`;
			info += `${theme.fg("dim", t("sessionInfo.total"))} ${stats.totalMessages}\n`;
			info += `${theme.fg("dim", t("sessionInfo.user"))} ${stats.userMessages}\n`;
			info += `${theme.fg("dim", t("sessionInfo.assistant"))} ${stats.assistantMessages}\n`;
			info += `${theme.fg("dim", t("sessionInfo.tools"))} ${t("sessionInfo.toolsCount", { calls: stats.toolCalls, results: stats.toolResults })}\n\n`;
			info += `${theme.bold(t("sessionInfo.tokens"))}\n`;
			// "Input" is the full prompt volume. With cache activity, split it into
			// cached (served from cache) vs uncached (everything else) - the only
			// provider-independent split. Cache writes, where reported, are a detail
			// of the uncached portion.
			const { input, cacheRead, cacheWrite } = stats.tokens;
			const promptTokens = input + cacheRead + cacheWrite;
			const hitRatePercent = computeCacheHitRate(stats.tokens);
			info += `${theme.fg("dim", t("sessionInfo.input"))} ${promptTokens.toLocaleString()}\n`;
			if (hitRatePercent !== undefined) {
				const hitRate = theme.fg("dim", `(${hitRatePercent.toFixed(1)}%)`);
				info += `  ${theme.fg("dim", t("sessionInfo.cached"))} ${cacheRead.toLocaleString()} ${hitRate}\n`;
				const written =
					cacheWrite > 0
						? ` ${theme.fg("dim", t("sessionInfo.writtenToCache", { count: cacheWrite.toLocaleString() }))}`
						: "";
				info += `  ${theme.fg("dim", t("sessionInfo.uncached"))} ${(input + cacheWrite).toLocaleString()}${written}\n`;
			}
			info += `${theme.fg("dim", t("sessionInfo.output"))} ${stats.tokens.output.toLocaleString()}\n`;
			info += `${theme.fg("dim", t("sessionInfo.total"))} ${stats.tokens.total.toLocaleString()}\n`;

			info += `\n${theme.bold(t("sessionInfo.cacheWarming"))}\n`;
			info += `${theme.fg("dim", t("sessionInfo.mode"))} ${cacheWarmingMode}\n`;
			info += `${theme.fg("dim", t("sessionInfo.status"))} ${cacheWarmingStatus ? formatCacheWarmingStatus(cacheWarmingStatus) : t("sessionInfo.cacheWarmingInactive")}\n`;
			const decision = cacheWarmingStatus?.decision;
			if (decision?.economicsAvailable) {
				info += `${theme.fg("dim", t("sessionInfo.cacheMissPenalty"))} $${decision.missCost.toFixed(3)}\n`;
				info += `${theme.fg("dim", t("sessionInfo.refreshCost"))} $${decision.warmCost.toFixed(3)}\n`;
			}

			if (stats.cost > 0 || cacheWaste.missedTokens > 0) {
				info += `\n${theme.bold(t("sessionInfo.cost"))}\n`;
				info += `${theme.fg("dim", t("sessionInfo.total"))} $${stats.cost.toFixed(3)}`;
				// A single entry repeats the total, unless it names a model other than the selected one.
				if (usageBreakdown.length > 1 || usageBreakdown[0]?.key !== selectedModelKey) {
					for (const entry of usageBreakdown) {
						info += `\n  ${theme.fg("dim", `${entry.key}:`)} $${entry.cost.toFixed(3)} ${theme.fg("dim", t("sessionInfo.tokensDetail", { count: formatTokens(entry.tokens) }))}`;
					}
				}
				if (cacheWaste.missedTokens > 0) {
					const missLabel =
						cacheWaste.missCount === 1
							? t("sessionInfo.missOne", { count: cacheWaste.missCount })
							: t("sessionInfo.missMany", { count: cacheWaste.missCount });
					const detail = t("sessionInfo.missDetail", {
						tokens: cacheWaste.missedTokens.toLocaleString(),
						misses: missLabel,
					});
					info +=
						cacheWaste.missedCost >= 0.0001
							? `\n${theme.fg("dim", t("sessionInfo.cacheRebilled"))} $${cacheWaste.missedCost.toFixed(3)} ${theme.fg("dim", `(${detail})`)}`
							: `\n${theme.fg("dim", t("sessionInfo.cacheRebilled"))} ${detail}`;
				}
			}
			return info;
		};

		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new ThemedText(renderInfo, 1, 0));
		this.ui.requestRender();
	}

	private handleChangelogCommand(): void {
		const changelogPath = getChangelogPath();
		const allEntries = parseChangelog(changelogPath);

		const changelogMarkdown =
			allEntries.length > 0
				? allEntries
						.reverse()
						.map((e) => normalizeChangelogLinks(e.content, e))
						.join("\n\n")
				: t("changelog.empty");

		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new DynamicBorder());
		this.chatContainer.addChild(new ThemedText(() => theme.bold(theme.fg("accent", t("changelog.title"))), 1, 0));
		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new Markdown(changelogMarkdown, 1, 1, this.getMarkdownThemeWithSettings()));
		this.chatContainer.addChild(new DynamicBorder());
		this.ui.requestRender();
	}

	/**
	 * Get capitalized display string for an app keybinding action.
	 */
	private getAppKeyDisplay(action: AppKeybinding): string {
		return keyDisplayText(action);
	}

	/**
	 * Get capitalized display string for an editor keybinding action.
	 */
	private getEditorKeyDisplay(action: Keybinding): string {
		return keyDisplayText(action);
	}

	private handleHotkeysCommand(): void {
		// Navigation keybindings
		const cursorUp = this.getEditorKeyDisplay("tui.editor.cursorUp");
		const cursorDown = this.getEditorKeyDisplay("tui.editor.cursorDown");
		const cursorLeft = this.getEditorKeyDisplay("tui.editor.cursorLeft");
		const cursorRight = this.getEditorKeyDisplay("tui.editor.cursorRight");
		const cursorWordLeft = this.getEditorKeyDisplay("tui.editor.cursorWordLeft");
		const cursorWordRight = this.getEditorKeyDisplay("tui.editor.cursorWordRight");
		const cursorLineStart = this.getEditorKeyDisplay("tui.editor.cursorLineStart");
		const cursorLineEnd = this.getEditorKeyDisplay("tui.editor.cursorLineEnd");
		const jumpForward = this.getEditorKeyDisplay("tui.editor.jumpForward");
		const jumpBackward = this.getEditorKeyDisplay("tui.editor.jumpBackward");
		const pageUp = this.getEditorKeyDisplay("tui.editor.pageUp");
		const pageDown = this.getEditorKeyDisplay("tui.editor.pageDown");

		// Editing keybindings
		const submit = this.getEditorKeyDisplay("tui.input.submit");
		const newLine = this.getEditorKeyDisplay("tui.input.newLine");
		const deleteWordBackward = this.getEditorKeyDisplay("tui.editor.deleteWordBackward");
		const deleteWordForward = this.getEditorKeyDisplay("tui.editor.deleteWordForward");
		const deleteToLineStart = this.getEditorKeyDisplay("tui.editor.deleteToLineStart");
		const deleteToLineEnd = this.getEditorKeyDisplay("tui.editor.deleteToLineEnd");
		const yank = this.getEditorKeyDisplay("tui.editor.yank");
		const yankPop = this.getEditorKeyDisplay("tui.editor.yankPop");
		const undo = this.getEditorKeyDisplay("tui.editor.undo");
		const tab = this.getEditorKeyDisplay("tui.input.tab");

		// App keybindings
		const interrupt = this.getAppKeyDisplay("app.interrupt");
		const clear = this.getAppKeyDisplay("app.clear");
		const exit = this.getAppKeyDisplay("app.exit");
		const suspend = this.getAppKeyDisplay("app.suspend");
		const cycleThinkingLevel = this.getAppKeyDisplay("app.thinking.cycle");
		const cycleModelForward = this.getAppKeyDisplay("app.model.cycleForward");
		const selectModel = this.getAppKeyDisplay("app.model.select");
		const expandTools = this.getAppKeyDisplay("app.tools.expand");
		const toggleThinking = this.getAppKeyDisplay("app.thinking.toggle");
		const externalEditor = this.getAppKeyDisplay("app.editor.external");
		const cycleModelBackward = this.getAppKeyDisplay("app.model.cycleBackward");
		const copyMessage = this.getAppKeyDisplay("app.message.copy");
		const followUp = this.getAppKeyDisplay("app.message.followUp");
		const dequeue = this.getAppKeyDisplay("app.message.dequeue");
		const pasteImage = this.getAppKeyDisplay("app.clipboard.pasteImage");

		const tableHeader = t("help.tableHeader");
		let hotkeys = `
**${t("help.navigation")}**
${tableHeader}
| \`${cursorUp}\` / \`${cursorDown}\` / \`${cursorLeft}\` / \`${cursorRight}\` | ${t("help.moveCursor")} |
| \`${cursorWordLeft}\` / \`${cursorWordRight}\` | ${t("help.moveByWord")} |
| \`${cursorLineStart}\` | ${t("help.lineStart")} |
| \`${cursorLineEnd}\` | ${t("help.lineEnd")} |
| \`${jumpForward}\` | ${t("help.jumpForward")} |
| \`${jumpBackward}\` | ${t("help.jumpBackward")} |
| \`${pageUp}\` / \`${pageDown}\` | ${t("help.scrollPage")} |

**${t("help.editing")}**
${tableHeader}
| \`${submit}\` | ${t("help.sendMessage")} |
| \`${newLine}\` | ${process.platform === "win32" ? t("help.newLineWindows") : t("help.newLine")} |
| \`${deleteWordBackward}\` | ${t("help.deleteWordBackward")} |
| \`${deleteWordForward}\` | ${t("help.deleteWordForward")} |
| \`${deleteToLineStart}\` | ${t("help.deleteToLineStart")} |
| \`${deleteToLineEnd}\` | ${t("help.deleteToLineEnd")} |
| \`${yank}\` | ${t("help.yank")} |
| \`${yankPop}\` | ${t("help.yankPop")} |
| \`${undo}\` | ${t("help.undo")} |

**${t("help.other")}**
${tableHeader}
| \`${tab}\` | ${t("help.pathCompletion")} |
| \`${interrupt}\` | ${t("help.cancelOrAbort")} |
| \`${clear}\` | ${t("help.clearOrExit")} |
| \`${exit}\` | ${t("help.exitEmpty")} |
| \`${suspend}\` | ${t("help.suspend")} |
| \`${cycleThinkingLevel}\` | ${t("help.cycleThinking")} |
| \`${cycleModelForward}\` / \`${cycleModelBackward}\` | ${t("help.cycleModels")} |
| \`${selectModel}\` | ${t("help.selectModel")} |
| \`${expandTools}\` | ${t("help.toggleTools")} |
| \`${toggleThinking}\` | ${t("help.toggleThinking")} |
| \`${externalEditor}\` | ${t("help.externalEditor")} |
| \`${copyMessage}\` | ${t("help.copyMessage")} |
| \`${followUp}\` | ${t("help.queueFollowUp")} |
| \`${dequeue}\` | ${t("help.restoreQueued")} |
| \`${pasteImage}\` | ${t("help.pasteClipboard")} |
| \`/\` | ${t("help.slashCommands")} |
| \`!\` | ${t("help.runBash")} |
| \`!!\` | ${t("help.runBashNoContext")} |
`;

		// Add extension-registered shortcuts
		const extensionRunner = this.session.extensionRunner;
		const shortcuts = extensionRunner.getShortcuts(this.keybindings.getEffectiveConfig());
		if (shortcuts.size > 0) {
			hotkeys += `
**${t("help.extensions")}**
${tableHeader}
`;
			for (const [key, shortcut] of shortcuts) {
				const description = shortcut.description ?? shortcut.extensionPath;
				const keyDisplay = formatKeyText(key, { capitalize: true });
				hotkeys += `| \`${keyDisplay}\` | ${description} |\n`;
			}
		}

		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new DynamicBorder());
		this.chatContainer.addChild(new ThemedText(() => theme.bold(theme.fg("accent", t("help.title"))), 1, 0));
		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new Markdown(hotkeys.trim(), 1, 1, this.getMarkdownThemeWithSettings()));
		this.chatContainer.addChild(new DynamicBorder());
		this.ui.requestRender();
	}

	private async handleClearCommand(): Promise<void> {
		this.clearStatusIndicator();
		try {
			const result = await this.runtimeHost.newSession();
			if (result.cancelled) {
				return;
			}
			this.ui.requestRender();
		} catch (error: unknown) {
			await this.handleFatalRuntimeError(t("error.createSession"), error);
		}
	}

	private handleDebugCommand(): void {
		const width = this.ui.terminal.columns;
		const height = this.ui.terminal.rows;
		const allLines = this.ui.render(width);

		const debugLogPath = getDebugLogPath();
		const debugData = [
			`Debug output at ${new Date().toISOString()}`,
			`Terminal: ${width}x${height}`,
			`Total lines: ${allLines.length}`,
			"",
			"=== All rendered lines with visible widths ===",
			...allLines.map((line, idx) => {
				const vw = visibleWidth(line);
				const escaped = JSON.stringify(line);
				return `[${idx}] (w=${vw}) ${escaped}`;
			}),
			"",
			"=== Agent messages (JSONL) ===",
			...this.session.messages.map((msg) => JSON.stringify(msg)),
			"",
		].join("\n");

		fs.mkdirSync(path.dirname(debugLogPath), { recursive: true });
		fs.writeFileSync(debugLogPath, debugData);

		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(
			new ThemedText(
				() => `${theme.fg("accent", t("status.debugLogWritten"))}\n${theme.fg("muted", debugLogPath)}`,
				1,
				1,
			),
		);
		this.ui.requestRender();
	}

	private handleArminSaysHi(): void {
		if (playArmin3d(this.renderer)) return;
		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new ArminComponent(this.ui));
		this.ui.requestRender();
	}

	private handleDementedDelves(): void {
		this.chatContainer.addChild(new Spacer(1));
		this.chatContainer.addChild(new EarendilAnnouncementComponent());
		this.ui.requestRender();
	}

	private async handleBashCommand(command: string, excludeFromContext = false): Promise<void> {
		const extensionRunner = this.session.extensionRunner;

		// Emit user_bash event to let extensions intercept
		let eventResult: UserBashEventResult | undefined;
		try {
			eventResult = await extensionRunner.emitUserBash({
				type: "user_bash",
				command,
				excludeFromContext,
				cwd: this.sessionManager.getCwd(),
			});
		} catch {
			// The extension runner already reported the error. Do not fall back to local execution.
			return;
		}

		// If extension returned a full result, use it directly
		if (eventResult?.result) {
			const result = eventResult.result;

			// Create UI component for display
			this.bashComponent = new BashExecutionComponent(command, this.ui, excludeFromContext, this.outputPad);
			if (this.session.isStreaming) {
				this.pendingMessagesContainer.addChild(this.bashComponent);
				this.pendingBashComponents.push(this.bashComponent);
			} else {
				this.chatContainer.addChild(this.bashComponent);
			}

			// Show output and complete
			if (result.output) {
				this.bashComponent.appendOutput(result.output);
			}
			this.bashComponent.setComplete(
				result.exitCode,
				result.cancelled,
				result.truncated ? ({ truncated: true, content: result.output } as TruncationResult) : undefined,
				result.fullOutputPath,
			);

			// Record the result in session
			this.session.recordBashResult(command, result, { excludeFromContext });
			this.bashComponent = undefined;
			this.ui.requestRender();
			return;
		}

		// Normal execution path (possibly with custom operations)
		const isDeferred = this.session.isStreaming;
		this.bashComponent = new BashExecutionComponent(command, this.ui, excludeFromContext, this.outputPad);

		if (isDeferred) {
			// Show in pending area when agent is streaming
			this.pendingMessagesContainer.addChild(this.bashComponent);
			this.pendingBashComponents.push(this.bashComponent);
		} else {
			// Show in chat immediately when agent is idle
			this.chatContainer.addChild(this.bashComponent);
		}
		this.ui.requestRender();

		try {
			const result = await this.session.executeBash(
				command,
				(chunk) => {
					if (this.bashComponent) {
						this.bashComponent.appendOutput(chunk);
						this.ui.requestRender();
					}
				},
				{ excludeFromContext, operations: eventResult?.operations },
			);

			if (this.bashComponent) {
				this.bashComponent.setComplete(
					result.exitCode,
					result.cancelled,
					result.truncated ? ({ truncated: true, content: result.output } as TruncationResult) : undefined,
					result.fullOutputPath,
				);
			}
		} catch (error) {
			if (this.bashComponent) {
				this.bashComponent.setComplete(undefined, false);
			}
			this.showError(
				t("error.bashFailed", { error: error instanceof Error ? error.message : t("common.unknownError") }),
			);
		}

		this.bashComponent = undefined;
		this.ui.requestRender();
	}

	private async handleCompactCommand(customInstructions?: string): Promise<void> {
		this.clearStatusIndicator();

		try {
			await this.session.compact(customInstructions);
		} catch {
			// Ignore, will be emitted as an event
		}
	}

	stop(): void {
		this.disposeActiveSelector();
		if (this.settingsManager.getShowTerminalProgress()) {
			this.ui.terminal.setProgress(false);
		}
		this.clearStatusIndicator();
		this.themeController.disableAutoSync();
		this.clearExtensionTerminalInputListeners();
		this.footer.dispose();
		this.footerDataProvider.dispose();
		if (this.unsubscribe) {
			this.unsubscribe();
		}
		this.unsubscribeFocusInput?.();
		this.unsubscribeFocusInput = undefined;
		for (const unsubscribe of this.orchestratorPanelUnsubscribes.splice(0)) unsubscribe();
		this.orchestratorPanelHostUnsubscribe?.();
		this.orchestratorPanelHostUnsubscribe = undefined;
		if (this.orchestratorPanelRefreshTimer) clearTimeout(this.orchestratorPanelRefreshTimer);
		this.orchestratorPanelRefreshTimer = undefined;
		if (this.pendingViewRefreshTimer) clearTimeout(this.pendingViewRefreshTimer);
		this.pendingViewRefreshTimer = undefined;
		if (this.isInitialized) {
			this.stopInteractiveTui();
			this.isInitialized = false;
		}
		this.unregisterSignalHandlers();
	}
}
