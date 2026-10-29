import type { AgentMessage } from "vanora/agent";
import type { AssistantMessage, UserMessage } from "vanora/ai";
import { Container, type MarkdownTheme, stripTerminalSequences } from "vanora/tui";
import { beforeEach, describe, expect, it } from "vitest";
import { AssistantMessageComponent } from "../src/modes/interactive/components/assistant-message.ts";
import { InteractiveMode } from "../src/modes/interactive/interactive-mode.ts";
import { getMarkdownTheme, initTheme } from "../src/modes/interactive/theme/theme.ts";

type ChatContext = {
	conversationStarted: boolean;
	chatContainer: Container;
	ui: { mode: "fullscreen" };
	hideThinkingBlock: boolean;
	hiddenThinkingLabel: string;
	outputPad: number;
	activeAssistantBlock: AssistantMessageComponent | undefined;
	submittedUserMessage: undefined;
	showMessageBlock: () => boolean;
	messageTerminalColumns: () => number;
	getMarkdownThemeWithSettings: () => MarkdownTheme;
	getMarkdownTransformers: () => [];
	getUserMessageText(this: ChatContext, message: UserMessage): string;
	startConversation(this: ChatContext, text?: string): void;
	addMessageToChat(this: ChatContext, message: AgentMessage): AssistantMessageComponent | undefined;
};

const prototype = InteractiveMode.prototype as unknown as ChatContext;

function createContext(): ChatContext {
	return {
		conversationStarted: true,
		chatContainer: new Container(),
		ui: { mode: "fullscreen" },
		hideThinkingBlock: false,
		hiddenThinkingLabel: "Thinking...",
		outputPad: 1,
		activeAssistantBlock: undefined,
		submittedUserMessage: undefined,
		showMessageBlock: () => true,
		messageTerminalColumns: () => 120,
		getMarkdownThemeWithSettings: getMarkdownTheme,
		getMarkdownTransformers: () => [],
		getUserMessageText: prototype.getUserMessageText,
		startConversation: prototype.startConversation,
		addMessageToChat: prototype.addMessageToChat,
	};
}

function assistantMessage(text: string): AssistantMessage {
	return {
		role: "assistant",
		content: [{ type: "text", text }],
		api: "openai-responses",
		provider: "openai",
		model: "test",
		timestamp: 0,
		stopReason: "stop",
		usage: {
			input: 0,
			output: 0,
			cacheRead: 0,
			cacheWrite: 0,
			totalTokens: 0,
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
		},
	};
}

function userMessage(text: string): UserMessage {
	return { role: "user", content: text, timestamp: 0 };
}

describe("InteractiveMode assistant turn blocks", () => {
	beforeEach(() => initTheme("dark", false));

	it("reuses one block across the assistant messages of a turn and starts a new one after a user message", () => {
		const context = createContext();
		const add = (message: AgentMessage) => context.addMessageToChat.call(context, message);

		const first = add(assistantMessage("First."));
		const second = add(assistantMessage("Second."));

		expect(second).toBe(first);
		expect(context.chatContainer.children.filter((child) => child instanceof AssistantMessageComponent)).toHaveLength(
			1,
		);
		const lines = context.chatContainer.render(60).map(stripTerminalSequences);
		expect(lines.join("\n")).toContain("First.");
		expect(lines.join("\n")).toContain("Second.");
		expect(lines.filter((line) => line.trim()).every((line) => line.startsWith("▌"))).toBe(true);

		add(userMessage("Next question."));
		const third = add(assistantMessage("Third."));

		expect(third).not.toBe(first);
		expect(context.chatContainer.children.filter((child) => child instanceof AssistantMessageComponent)).toHaveLength(
			2,
		);
	});

	it("keeps the turn block active for tools until the turn ends", () => {
		const context = createContext();
		const block = context.addMessageToChat.call(context, assistantMessage("Reading."));

		expect(context.activeAssistantBlock).toBe(block);
		expect(block?.toolComponents).toHaveLength(0);
	});
});
