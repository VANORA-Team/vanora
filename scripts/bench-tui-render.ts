/**
 * Measures how long one frame takes to compose, so rendering changes can be compared.
 *
 * Run from the repository root:
 *   node --import ./packages/coding-agent/src/experimental/source-resolver.ts scripts/bench-tui-render.ts
 *
 * The synthetic transcript has the shape that used to be slow: assistant messages with
 * syntax-highlighted code plus bash tool output. "regular" measures the whole-document render
 * path, "fullscreen" measures one layout frame at 120x40.
 */
import { Frame } from "../packages/tui/src/components/frame.ts";
import { Spacer } from "../packages/tui/src/components/spacer.ts";
import { Text } from "../packages/tui/src/components/text.ts";
import { renderLayoutFrame } from "../packages/tui/src/layout.ts";
import { Container } from "../packages/tui/src/tui.ts";
import { VirtualStack } from "../packages/tui/src/components/virtual-stack.ts";
import type { TUI } from "../packages/tui/src/tui.ts";
import type { AssistantMessage } from "../packages/ai/src/types.ts";
import { createChatViewport } from "../packages/coding-agent/src/modes/interactive/chat-viewport.ts";
import { AssistantMessageComponent } from "../packages/coding-agent/src/modes/interactive/components/assistant-message.ts";
import { ToolExecutionComponent } from "../packages/coding-agent/src/modes/interactive/components/tool-execution.ts";
import { UserMessageComponent } from "../packages/coding-agent/src/modes/interactive/components/user-message.ts";
import { initTheme } from "../packages/coding-agent/src/modes/interactive/theme/theme.ts";

initTheme("dark", false);

const usage = {
	input: 0,
	output: 0,
	cacheRead: 0,
	cacheWrite: 0,
	totalTokens: 0,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
};
const code = Array.from(
	{ length: 20 },
	(_, index) => `  const refreshToken${index} = await client.refresh({ id: ${index}, retries: 3 }); // step ${index}`,
).join("\n");
const answer = `Here is the handler:\n\n\`\`\`ts\n${code}\n\`\`\`\n\nThat should fix it.`;
const ui = { requestRender: () => {} } as unknown as TUI;

function assistantMessage(text: string, toolCallId: string): AssistantMessage {
	return {
		role: "assistant",
		api: "openai-responses",
		provider: "openai",
		model: "test",
		timestamp: 0,
		stopReason: "toolUse",
		usage,
		content: [
			{ type: "text", text },
			{ type: "toolCall", id: toolCallId, name: "bash", arguments: { command: "rg refresh src" } },
		],
	};
}

function buildChat(messages: number): Container {
	const chat = new VirtualStack();
	for (let index = 0; index < messages; index++) {
		chat.addChild(
			new UserMessageComponent("Question about the login flow", undefined, 1, [], undefined, undefined, () => 120),
		);
		chat.addChild(new Spacer(1));
		const assistant = new AssistantMessageComponent(
			undefined,
			false,
			undefined,
			"Thinking...",
			1,
			[],
			undefined,
			undefined,
			() => true,
		);
		assistant.updateContent(assistantMessage(answer, `call-${index}`));
		const tool = new ToolExecutionComponent(
			"bash",
			`call-${index}`,
			{ command: "rg refresh src" },
			{ outputPad: 1 },
			undefined,
			ui,
			process.cwd(),
		);
		tool.markExecutionStarted();
		tool.updateResult({
			content: [
				{
					type: "text",
					text: Array.from({ length: 12 }, (_, line) => `src/auth.ts:${line}: refreshToken(${line})`).join("\n"),
				},
			],
			isError: false,
			durationMs: 10,
		});
		assistant.addTool(tool);
		chat.addChild(assistant);
		chat.addChild(new Spacer(1));
	}
	return chat;
}

function measure(label: string, render: () => unknown, frames = 10): void {
	render();
	const start = process.hrtime.bigint();
	for (let frame = 0; frame < frames; frame++) render();
	const perFrame = Number(process.hrtime.bigint() - start) / 1e6 / frames;
	console.log(`${label.padEnd(42)} ${perFrame.toFixed(2)} ms/frame`);
}

for (const messages of [100, 500, 2000]) {
	const chat = buildChat(messages);
	const framed = new Frame(chat, { title: "Chat" });
	const viewport = createChatViewport({
		document: chat,
		pendingMessages: new Container(),
		status: new Container(),
		editor: new Text("input", 0, 0),
		footer: new Container(),
	});
	measure(`regular, ${messages} messages`, () => framed.render(120));
	measure(`fullscreen, ${messages} messages`, () => renderLayoutFrame(viewport.root, 120, 40, () => {}));
}
