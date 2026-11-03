import { existsSync } from "node:fs";
import notifier from "node-notifier";
import { getBundledInteractiveAssetPath } from "../config.ts";
import type { TaskCompletionNotificationMode } from "./settings-schema.ts";

const MAX_SUMMARY_LENGTH = 180;

interface NotificationMessage {
	role: string;
	content?: string | ReadonlyArray<{ type: string; text?: string }>;
	stopReason?: string;
	errorMessage?: string;
}

interface NotificationSession {
	state: { messages: readonly NotificationMessage[] };
	getLastAssistantText(): string | undefined;
}

function summarize(text: string | undefined): string {
	const normalized = text
		?.replace(/[\r\n]+/g, " ")
		.replace(/\s+/g, " ")
		.trim();
	if (!normalized) return "";
	return normalized.length > MAX_SUMMARY_LENGTH ? `${normalized.slice(0, MAX_SUMMARY_LENGTH - 1)}…` : normalized;
}

function lastMessage(
	session: NotificationSession,
	role: "user" | "assistant",
	startIndex = 0,
): NotificationMessage | undefined {
	for (let index = session.state.messages.length - 1; index >= startIndex; index--) {
		const message = session.state.messages[index];
		if (message?.role === role) return message;
	}
	return undefined;
}

function getNotificationContent(session: NotificationSession, aborted: boolean): { title: string; message: string } {
	const lastUserIndex = session.state.messages.findLastIndex((message) => message.role === "user");
	const userMessage = lastUserIndex >= 0 ? session.state.messages[lastUserIndex] : undefined;
	const assistantMessage = lastMessage(session, "assistant", lastUserIndex + 1);
	const userText =
		userMessage?.content === undefined
			? undefined
			: typeof userMessage.content === "string"
				? userMessage.content
				: userMessage.content
						.filter((part) => part.type === "text")
						.map((part) => part.text ?? "")
						.join("");
	const task = summarize(userText) || "Agent run";

	let title = "Task completed";
	let result = summarize(session.getLastAssistantText()) || "The task finished without a text response.";
	if (aborted || assistantMessage?.stopReason === "aborted") {
		title = "Task aborted";
		result = summarize(assistantMessage?.errorMessage) || "The run was stopped before completion.";
	} else if (assistantMessage?.stopReason === "error") {
		title = "Task failed";
		result = summarize(assistantMessage.errorMessage) || "The model returned an error.";
	} else if (assistantMessage?.stopReason === "length") {
		title = "Task incomplete";
		result = "The response was truncated at the model output limit.";
	}

	return {
		title: `Vanora · ${title}`,
		message: `Task: ${task}\nResult: ${result}`,
	};
}

/**
 * Notify the user after an agent run has fully settled.
 *
 * Desktop notification support varies by platform and may be unavailable in a
 * headless environment. Notification failures are deliberately ignored so
 * they cannot change the outcome of the agent run.
 */
export function notifyTaskCompletion(
	session: NotificationSession,
	aborted: boolean,
	mode: TaskCompletionNotificationMode,
	isBackground: boolean,
): void {
	if (mode === "off" || (mode === "background" && !isBackground)) return;
	try {
		const notification = getNotificationContent(session, aborted);
		const icon = getBundledInteractiveAssetPath("vanora-icon.png");
		const notificationOptions: { title: string; message: string; icon?: string; appID?: string } = {
			...notification,
			...(existsSync(icon) ? { icon } : {}),
		};
		if (process.platform === "win32") notificationOptions.appID = "Vanora";
		notifier.notify(notificationOptions, () => undefined);
	} catch {
		// Desktop notifications are best effort.
	}
}
