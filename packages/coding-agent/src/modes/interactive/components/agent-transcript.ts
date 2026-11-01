import type { AgentMessage } from "@vanora/agent";
import {
	type Focusable,
	getKeybindings,
	Spacer,
	type TuiMouseDispatchResult,
	type TuiMouseEvent,
	VirtualStack,
} from "@vanora/tui";
import { t } from "../../../core/i18n/index.ts";
import type { ScheduledTask } from "../../../core/task-scheduler.ts";
import { theme } from "../theme/theme.ts";
import { keyHint } from "./keybinding-hints.ts";
import { formatTaskStatus } from "./orchestrator-panel.ts";
import { ThemedText } from "./themed-text.ts";

export interface AgentTranscriptAgent {
	taskId: string;
	role: string;
	task: string;
	status: ScheduledTask["status"];
}

export interface AgentTranscriptInput {
	agent?: AgentTranscriptAgent;
	/** False when the child session is gone, even if its task row still exists. */
	sessionAvailable: boolean;
	messages?: readonly AgentMessage[];
}

export type AgentTranscriptBody =
	| { kind: "messages"; messages: readonly AgentMessage[] }
	| { kind: "empty"; notice: string }
	| { kind: "missing"; notice: string };

export interface AgentTranscriptPlan {
	readOnlyLabel: string;
	backHint: string;
	title: string;
	body: AgentTranscriptBody;
}

const MAX_TITLE_LENGTH = 72;

function cleanText(value: string): string {
	return value
		.replace(/[\x00-\x1f\x7f]/g, " ")
		.replace(/\s+/g, " ")
		.trim();
}

function truncateText(value: string, maxLength: number): string {
	return value.length > maxLength ? `${value.slice(0, maxLength - 1)}…` : value;
}

/**
 * Decide what the read-only child transcript shows. Keeping this separate from the component makes
 * the missing/empty/messages states testable without a terminal.
 */
export function planAgentTranscript(input: AgentTranscriptInput): AgentTranscriptPlan {
	const readOnlyLabel = t("orchestrator.agentView.readOnly");
	const backHint = t("orchestrator.agentView.backHint");
	const agent = input.agent;
	if (!agent) {
		return {
			readOnlyLabel,
			backHint,
			title: "",
			body: { kind: "missing", notice: t("orchestrator.agentView.missing") },
		};
	}
	const title = [
		agent.role,
		truncateText(cleanText(agent.task), MAX_TITLE_LENGTH),
		formatTaskStatus(agent.status),
	].join(" · ");
	if (!input.sessionAvailable || !input.messages) {
		// A queued task has no child session yet; that is normal progress, not a broken view.
		if (agent.status === "queued") {
			return { readOnlyLabel, backHint, title, body: { kind: "empty", notice: t("orchestrator.agentView.queued") } };
		}
		return {
			readOnlyLabel,
			backHint,
			title,
			body: { kind: "missing", notice: t("orchestrator.agentView.missing") },
		};
	}
	if (input.messages.length === 0) {
		return {
			readOnlyLabel,
			backHint,
			title,
			body: { kind: "empty", notice: t("orchestrator.agentView.empty") },
		};
	}
	return {
		readOnlyLabel,
		backHint,
		title,
		body: { kind: "messages", messages: input.messages },
	};
}

/**
 * Hosts one child transcript. Content is rebuilt only when the host asks for it, and only the back
 * keybinding is accepted: no editable text, submissions, aborts, or model actions can reach the
 * root session.
 */
export class AgentTranscriptView extends VirtualStack implements Focusable {
	private _focused = false;
	private plan?: AgentTranscriptPlan;
	private renderMessages?: (target: AgentTranscriptView, messages: readonly AgentMessage[]) => void;

	onBack?: () => void;

	get focused(): boolean {
		return this._focused;
	}

	set focused(value: boolean) {
		this._focused = value;
	}

	setContent(
		plan: AgentTranscriptPlan,
		renderMessages?: (target: AgentTranscriptView, messages: readonly AgentMessage[]) => void,
	): void {
		this.plan = plan;
		this.renderMessages = renderMessages;
		this.rebuild();
	}

	override handleMouse(event: TuiMouseEvent): TuiMouseDispatchResult | undefined {
		// Leave press/drag/release unhandled so the renderer's screen-level text selection can run
		// over the transcript rows (drag to select, release to copy). Only the synthesized click
		// focuses the pane.
		if (event.button === "left" && event.type === "click") {
			return {
				handled: true,
				focus: true,
				target: {
					component: this,
					originX: event.screenX - event.x,
					originY: event.screenY - event.y,
					width: event.width,
					height: event.height,
				},
			};
		}
		return super.handleMouse(event);
	}

	handleInput(data: string): void {
		const kb = getKeybindings();
		// The back binding alone is not a safe trap: a user can unbind it. The standard cancel
		// binding is always accepted so Escape/Ctrl+C can still leave the read-only view.
		if (kb.matches(data, "app.orchestrator.agentView.back") || kb.matches(data, "tui.select.cancel")) {
			this.onBack?.();
		}
	}

	private rebuild(): void {
		this.clear();
		const plan = this.plan;
		if (!plan) return;

		this.addChild(
			new ThemedText(
				() => theme.fg("warning", `${plan.readOnlyLabel}${plan.title ? ` · ${plan.title}` : ""}`),
				1,
				0,
			),
		);
		this.addChild(new ThemedText(() => keyHint("app.orchestrator.agentView.back", plan.backHint), 1, 0));
		this.addChild(new Spacer(1));

		const body = plan.body;
		if (body.kind === "messages") {
			this.renderMessages?.(this, body.messages);
			return;
		}
		this.addChild(new ThemedText(() => theme.fg("muted", body.notice), 1, 0));
	}
}
