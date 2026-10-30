import type { AgentMessage } from "vanora/agent";
import type { AssistantMessage } from "vanora/ai";
import {
	Container,
	Image,
	isImageLine,
	type MarkdownTheme,
	resetCapabilitiesCache,
	setCapabilities,
	stripTerminalSequences,
} from "vanora/tui";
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

describe("InteractiveMode assistant message blocks", () => {
	beforeEach(() => initTheme("dark", false));

	it("gives each assistant message its own block, separated by an unshaded row", () => {
		const context = createContext();
		const add = (message: AgentMessage) => context.addMessageToChat.call(context, message);

		const first = add(assistantMessage("First."));
		const second = add(assistantMessage("Second."));

		expect(second).not.toBe(first);
		expect(context.chatContainer.children.filter((child) => child instanceof AssistantMessageComponent)).toHaveLength(
			2,
		);
		const lines = context.chatContainer.render(60).map(stripTerminalSequences);
		expect(lines.join("\n")).toContain("First.");
		expect(lines.join("\n")).toContain("Second.");
		expect(lines.filter((line) => line.trim()).every((line) => line.startsWith("▌"))).toBe(true);
		expect(lines.some((line) => line === "" || line.trim() === "")).toBe(true);
	});

	it("keeps tool rows with the assistant message that requested them", () => {
		const context = createContext();
		const first = context.addMessageToChat.call(context, assistantMessage("First."));
		const tool = { render: () => ["tool row"], invalidate: () => {} };
		first?.addTool(tool);

		const second = context.addMessageToChat.call(context, assistantMessage("Second."));

		expect(first?.toolComponents).toEqual([tool]);
		expect(second?.toolComponents).toHaveLength(0);
		expect(context.activeAssistantBlock).toBe(second);
	});

	it("does not truncate inline image escape rows", () => {
		const payload =
			"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
		for (const protocol of ["kitty", "iterm2"] as const) {
			setCapabilities({ images: protocol, trueColor: true, hyperlinks: true });
			try {
				const context = createContext();
				const block = context.addMessageToChat.call(context, assistantMessage("Reading."))!;
				block.addTool(new Image(payload, "image/png", { fallbackColor: (text) => text }, { maxWidthCells: 40 }));
				const imageLine = block.render(120).find((line) => isImageLine(line));
				expect(imageLine).toContain(payload);
			} finally {
				resetCapabilitiesCache();
			}
		}
	});
});
