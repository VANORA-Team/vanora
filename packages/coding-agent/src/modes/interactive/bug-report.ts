import * as path from "node:path";
import type { Container, EditorComponent, TUI } from "@vanora/tui";
import { getAuthCredential } from "../../cli/auth-command.ts";
import type { AgentSession } from "../../core/agent-session.ts";
import {
	BUG_REPORT_CUSTOM_ENTRY_TYPE,
	type BugReportBundle,
	type BugReportSessionEntryData,
	bugReportArchiveFileName,
	collectBugReportDiagnostics,
	collectBugReportMetadata,
	writeBugReportArchive,
} from "../../core/bug-report.ts";
import { uploadBugReport } from "../../core/bug-report-upload.ts";
import { clearCrashLog, readCrashLog } from "../../core/crash-log.ts";
import { t } from "../../core/i18n/index.ts";
import type { KeybindingsManager } from "../../core/keybindings.ts";
import { getRadiusGatewayUrl, RADIUS_PROVIDER_ID } from "../../core/radius.ts";
import { serializeSessionBranch } from "../../core/session-export.ts";
import { BorderedLoader } from "./components/bordered-loader.ts";
import { ExtensionEditorComponent } from "./components/extension-editor.ts";
import { ExtensionSelectorComponent } from "./components/extension-selector.ts";
import { createShareTrailingEntries } from "./session-share.ts";
import { theme } from "./theme/theme.ts";

interface BugReportContext {
	session: AgentSession;
	ui: TUI;
	editorContainer: Container;
	editor: EditorComponent;
	keybindings: KeybindingsManager;
	showStatus: (message: string) => void;
	showError: (message: string) => void;
}

interface BugReportOptions {
	hint?: string;
	includeSession: boolean;
	includeSummary: boolean;
	delivery: "upload" | "zip";
}

type Overlay = Container & { dispose?: () => void };

function disclaimer(): string {
	return t("bugReport.disclaimer");
}

function transcriptNote(): string {
	return t("bugReport.transcriptNote");
}

/** Run the `/bug` flow: consent, optional summary, then upload or export. */
export async function reportBug(context: BugReportContext, initialHint?: string): Promise<void> {
	const options = await promptForOptions(context, initialHint);
	if (!options) {
		context.showStatus(t("bugReport.cancelled"));
		return;
	}
	if (options.delivery === "upload" && process.env.VANORA_OFFLINE) {
		context.showError(t("bugReport.requiresOnline"));
		return;
	}

	let summary: string | undefined;
	if (options.includeSummary) {
		const loader = showLoader(
			context,
			t("bugReport.writingSummary", {
				model: context.session.model?.name ?? t("bugReport.currentModel"),
			}),
		);
		try {
			summary = await context.session.summarizeForBugReport({ hint: options.hint, signal: loader.signal });
		} catch (error: unknown) {
			restoreEditor(context, loader);
			if (loader.signal.aborted) context.showStatus(t("bugReport.cancelled"));
			else context.showError(t("bugReport.failedSummary", { error: errorMessage(error) }));
			return;
		}
		restoreEditor(context, loader);
		if (loader.signal.aborted) {
			context.showStatus(t("bugReport.cancelled"));
			return;
		}
	}

	let bundle: BugReportBundle;
	try {
		bundle = buildBundle(context.session, options, summary);
	} catch (error: unknown) {
		context.showError(t("bugReport.failedBuild", { error: errorMessage(error) }));
		return;
	}

	if (options.delivery === "upload") {
		const failure = await upload(context, bundle);
		if (failure === undefined) return;
		const exportZipLabel = t("bugReport.exportZip");
		const fallback = await choose(
			context,
			t("bugReport.uploadFailed"),
			[exportZipLabel, t("common.cancel")],
			t("bugReport.asZipPrompt", { failure }),
		);
		if (fallback !== exportZipLabel) {
			context.showStatus(t("bugReport.cancelled"));
			return;
		}
	}
	await exportZip(context, bundle);
}

async function promptForOptions(
	context: BugReportContext,
	initialHint: string | undefined,
): Promise<BugReportOptions | undefined> {
	const hint = await input(
		context,
		t("bugReport.title"),
		t("bugReport.whatWentWrong", { disclaimer: disclaimer() }),
		initialHint,
	);
	if (hint === null) return undefined;
	const noLabel = t("common.no");
	const includeTranscriptLabel = t("bugReport.includeTranscriptYes");
	const transcript = await choose(
		context,
		t("bugReport.includeTranscript"),
		[includeTranscriptLabel, noLabel],
		transcriptNote(),
	);
	if (!transcript) return undefined;
	const includeSession = transcript === includeTranscriptLabel;
	let includeSummary = false;
	if (!includeSession) {
		const model = context.session.model;
		const generateSummaryLabel = t("bugReport.generateSummaryYes");
		const summary = await choose(
			context,
			t("bugReport.attachSummary", { model: model?.name ?? t("bugReport.currentModel") }),
			[generateSummaryLabel, noLabel],
			t("bugReport.summaryProviderNote", {
				provider: model?.provider ?? t("bugReport.yourProvider"),
			}),
		);
		if (!summary) return undefined;
		includeSummary = summary === generateSummaryLabel;
	}
	const description = hint.trim();
	const uploadLabel = t("bugReport.upload");
	const exportZipLabel = t("bugReport.exportZip");
	const cancelLabel = t("common.cancel");
	const delivery = await choose(
		context,
		t("bugReport.formTitle"),
		[uploadLabel, exportZipLabel, cancelLabel],
		t("bugReport.formDescription", {
			description: description || t("bugReport.none"),
			transcript: includeSession ? t("bugReport.included") : t("bugReport.notIncluded"),
			summary: includeSummary
				? t("bugReport.writtenBy", {
						model: context.session.model?.name ?? t("bugReport.currentModel"),
					})
				: t("bugReport.none"),
			host: new URL(getRadiusGatewayUrl()).host,
		}),
	);
	if (!delivery || delivery === cancelLabel) return undefined;
	return {
		hint: description || undefined,
		includeSession,
		includeSummary,
		delivery: delivery === uploadLabel ? "upload" : "zip",
	};
}

function buildBundle(session: AgentSession, options: BugReportOptions, summary: string | undefined): BugReportBundle {
	const extensions = session.resourceLoader.getExtensions();
	return {
		metadata: collectBugReportMetadata({
			hint: options.hint,
			sessionId: session.sessionId,
			cwd: session.sessionManager.getCwd(),
			includeSession: options.includeSession,
			includeSummary: summary !== undefined,
			messageCount: session.messages.length,
			model: session.model,
			modelRuntime: session.modelRuntime,
			thinkingLevel: session.thinkingLevel,
			extensions: extensions.extensions,
			extensionErrors: extensions.errors,
			globalSettings: session.settingsManager.getGlobalSettings(),
			projectSettings: session.settingsManager.getProjectSettings(),
		}),
		diagnostics: collectBugReportDiagnostics(session.sessionManager, readCrashLog()),
		summary,
		sessionJsonl: options.includeSession
			? serializeSessionBranch(session.sessionManager, (parentId, timestamp) =>
					createShareTrailingEntries(session, parentId, timestamp),
				)
			: undefined,
	};
}

async function upload(context: BugReportContext, bundle: BugReportBundle): Promise<string | undefined> {
	const loader = showLoader(context, t("bugReport.uploading"));
	try {
		const provider = context.session.modelRuntime.getProvider(RADIUS_PROVIDER_ID);
		const token = provider
			? getAuthCredential(
					await context.session.modelRuntime.getAuth(RADIUS_PROVIDER_ID, { minOAuthValidityMs: 5 * 60_000 }),
				)
			: undefined;
		const result = await uploadBugReport(bundle, { token, signal: loader.signal });
		restoreEditor(context, loader);
		recordInSession(context.session, bundle, { delivery: "upload" });
		context.showStatus(t("bugReport.uploaded", { id: result.id }));
		return undefined;
	} catch (error: unknown) {
		restoreEditor(context, loader);
		if (loader.signal.aborted) {
			context.showStatus(t("bugReport.cancelled"));
			return undefined;
		}
		return errorMessage(error);
	}
}

async function exportZip(context: BugReportContext, bundle: BugReportBundle): Promise<void> {
	const archivePath = path.join(process.cwd(), bugReportArchiveFileName(bundle.metadata.id));
	try {
		await writeBugReportArchive(bundle, archivePath);
	} catch (error: unknown) {
		context.showError(t("bugReport.failedWrite", { error: errorMessage(error) }));
		return;
	}
	recordInSession(context.session, bundle, { delivery: "zip", path: archivePath });
	context.showStatus(t("bugReport.exported", { path: archivePath, id: bundle.metadata.id }));
}

function recordInSession(
	session: AgentSession,
	bundle: BugReportBundle,
	delivery: Pick<BugReportSessionEntryData, "delivery" | "path">,
): void {
	session.sessionManager.appendCustomEntry(BUG_REPORT_CUSTOM_ENTRY_TYPE, {
		id: bundle.metadata.id,
		createdAt: bundle.metadata.createdAt,
		hint: bundle.metadata.hint,
		sessionIncluded: bundle.metadata.session.included,
		summaryIncluded: bundle.metadata.session.summaryIncluded,
		...delivery,
	} satisfies BugReportSessionEntryData);
	if (bundle.diagnostics.crashes.length > 0) clearCrashLog();
}

function input(
	context: BugReportContext,
	title: string,
	description: string,
	initialValue?: string,
): Promise<string | null> {
	return new Promise((resolve) => {
		let component: ExtensionEditorComponent;
		const finish = (value: string | null) => {
			restoreEditor(context, component);
			resolve(value);
		};
		component = new ExtensionEditorComponent(
			context.ui,
			context.keybindings,
			title,
			initialValue,
			(value) => finish(value),
			() => finish(null),
			{ description },
			context.session.settingsManager.getExternalEditorCommand(),
		);
		showOverlay(context, component);
	});
}

function choose(
	context: BugReportContext,
	title: string,
	options: string[],
	description?: string,
): Promise<string | undefined> {
	return new Promise((resolve) => {
		let component: ExtensionSelectorComponent;
		const finish = (value?: string) => {
			restoreEditor(context, component);
			resolve(value);
		};
		component = new ExtensionSelectorComponent(title, options, finish, () => finish(), {
			tui: context.ui,
			description,
		});
		showOverlay(context, component);
	});
}

function showLoader(context: BugReportContext, message: string): BorderedLoader {
	const loader = new BorderedLoader(context.ui, theme, message);
	showOverlay(context, loader);
	return loader;
}

function showOverlay(context: BugReportContext, component: Overlay): void {
	context.editorContainer.clear();
	context.editorContainer.addChild(component);
	context.ui.setFocus(component);
	context.ui.requestRender();
}

function restoreEditor(context: BugReportContext, component: Overlay): void {
	component.dispose?.();
	context.editorContainer.clear();
	context.editorContainer.addChild(context.editor);
	context.ui.setFocus(context.editor);
	context.ui.requestRender();
}

function errorMessage(error: unknown): string {
	return error instanceof Error ? error.message : t("common.unknownError");
}
