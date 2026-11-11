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
	sessionName?: string;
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

function messageText(message: NotificationMessage | undefined): string | undefined {
	if (!message?.content) return undefined;
	if (typeof message.content === "string") return message.content;
	return message.content
		.filter((part) => part.type === "text")
		.map((part) => part.text ?? "")
		.join("");
}

function getNotificationContent(session: NotificationSession, aborted: boolean): { title: string; message: string } {
	const firstUserMessage = session.state.messages.find((message) => message.role === "user");
	const lastUserIndex = session.state.messages.findLastIndex((message) => message.role === "user");
	const assistantMessage = lastMessage(session, "assistant", lastUserIndex + 1);
	const title = session.sessionName?.trim() || summarize(messageText(firstUserMessage)) || "Vanora";

	let result = summarize(session.getLastAssistantText()) || "The task finished without a text response.";
	if (aborted || assistantMessage?.stopReason === "aborted") {
		result = summarize(assistantMessage?.errorMessage) || "The run was stopped before completion.";
	} else if (assistantMessage?.stopReason === "error") {
		result = summarize(assistantMessage.errorMessage) || "The model returned an error.";
	} else if (assistantMessage?.stopReason === "length") {
		result = "The response was truncated at the model output limit.";
	}

	return {
		title,
		message: result,
	};
}

/**
 * Show one desktop notification under the user's notification mode. Desktop notification support
 * varies by platform and may be unavailable in a headless environment, so failures are ignored.
 */
export function notifyDesktop(
	notification: { title: string; message: string },
	mode: TaskCompletionNotificationMode,
	isBackground: boolean,
): void {
	if (mode === "off" || (mode === "background" && !isBackground)) return;
	try {
		const icon = getBundledInteractiveAssetPath("vanora-notification-icon.png");
		const notificationOptions: { title: string; message: string; icon?: string; appID?: string } = {
			title: notification.title,
			message: summarize(notification.message),
			...(existsSync(icon) ? { icon } : {}),
		};
		if (process.platform === "win32") notificationOptions.appID = "Vanora";
		notifier.notify(notificationOptions, () => undefined);
	} catch {
		// Desktop notifications are best effort.
	}
}

/**
 * Notify the user after an agent run has fully settled. Notification failures are deliberately
 * ignored so they cannot change the outcome of the agent run.
 */
export function notifyTaskCompletion(
	session: NotificationSession,
	aborted: boolean,
	mode: TaskCompletionNotificationMode,
	isBackground: boolean,
): void {
	if (mode === "off" || (mode === "background" && !isBackground)) return;
	notifyDesktop(getNotificationContent(session, aborted), mode, isBackground);
}
