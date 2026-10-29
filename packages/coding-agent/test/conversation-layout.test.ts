import xterm from "@xterm/headless";
import type { AssistantMessage } from "vanora/ai";
import {
	resetCapabilitiesCache,
	setCapabilities,
	stripTerminalSequences,
	type TUI,
	type TuiMouseEvent,
	visibleWidth,
} from "vanora/tui";
import { afterEach, beforeEach, expect, test } from "vitest";
import { AssistantMessageComponent } from "../src/modes/interactive/components/assistant-message.ts";
import { ToolExecutionComponent } from "../src/modes/interactive/components/tool-execution.ts";
import { UserMessageComponent } from "../src/modes/interactive/components/user-message.ts";
import { initTheme } from "../src/modes/interactive/theme/theme.ts";

beforeEach(() => initTheme("dark", false));
afterEach(() => resetCapabilitiesCache());

async function renderTerminal(lines: string[], columns: number) {
	const terminal = new xterm.Terminal({ cols: columns, rows: lines.length + 1, allowProposedApi: true });
	await new Promise<void>((resolve) => terminal.write(lines.join("\r\n"), resolve));
	return terminal;
}

function message(
	content: AssistantMessage["content"],
	stopReason: AssistantMessage["stopReason"] = "stop",
): AssistantMessage {
	return {
		role: "assistant",
		content,
		api: "openai-responses",
		provider: "openai",
		model: "test",
		timestamp: 0,
		stopReason,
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

function assistant(content?: AssistantMessage, hidden = false, label = "Thinking..."): AssistantMessageComponent {
	return new AssistantMessageComponent(content, hidden, undefined, label, 1, [], undefined, undefined, () => true);
}

function user(text: string, columns = () => 120): UserMessageComponent {
	return new UserMessageComponent(text, undefined, 1, [], undefined, undefined, columns);
}

function fakeTui(): TUI {
	return { requestRender: () => {} } as unknown as TUI;
}

test.each(["dark", "light"])(
	"uses distinct half-width bars and full-width backgrounds without labels in %s mode",
	async (appearance) => {
		for (const trueColor of [true, false]) {
			setCapabilities({ images: null, trueColor, hyperlinks: false });
			initTheme(appearance, false);
			const userLines = user("Check login.").render(87);
			const replyLines = assistant(message([{ type: "text", text: "I will inspect login." }])).render(87);
			const userBody = userLines.find((line) => line.includes("Check"))!;
			const replyBody = replyLines.find((line) => line.includes("I will"))!;
			expect(stripTerminalSequences(userBody).trimEnd()).toBe("▌ Check login.");
			expect(stripTerminalSequences(replyBody).trimEnd()).toBe("▌ I will inspect login.");
			expect(stripTerminalSequences([...userLines, ...replyLines].join("\n"))).not.toMatch(/\b(You|Assistant)\b/);

			const colors = trueColor
				? appearance === "light"
					? [0xf4ecfc, 0xe7f6f8]
					: [0x261d35, 0x13272c]
				: appearance === "light"
					? [225, 195]
					: [53, 23];
			const terminal = await renderTerminal([userBody, replyBody, "outside"], 87);
			try {
				const buffer = terminal.buffer.active;
				expect(buffer.getLine(0)!.getCell(0)!.getFgColor()).not.toBe(buffer.getLine(1)!.getCell(0)!.getFgColor());
				for (const row of [0, 1]) {
					for (let column = 0; column < 87; column++) {
						const cell = buffer.getLine(row)!.getCell(column)!;
						expect(cell.isBgRGB()).toBe(trueColor);
						expect(cell.getBgColor()).toBe(colors[row]);
					}
				}
				expect(buffer.getLine(2)!.getCell(0)!.isBgDefault()).toBe(true);
			} finally {
				terminal.dispose();
			}
		}
	},
);

test("keeps both senders at the same left column before and after resizing", () => {
	const columns = { value: 120 };
	const userMessage = user("Check login.", () => columns.value);
	const reply = assistant(message([{ type: "text", text: "I will check login." }]));
	for (const [terminalColumns, width] of [
		[120, 87],
		[80, 78],
		[58, 56],
		[120, 87],
	]) {
		columns.value = terminalColumns!;
		const userBody = userMessage
			.render(width!)
			.map(stripTerminalSequences)
			.find((line) => line.includes("Check"))!;
		const replyBody = reply
			.render(width!)
			.map(stripTerminalSequences)
			.find((line) => line.includes("I will"))!;
		expect(userBody.indexOf("Check")).toBe(2);
		expect(replyBody.indexOf("I will")).toBe(2);
	}
});

test("marks every wrapped content row and keeps wide characters and code blocks inside the viewport", () => {
	const text = `A long request with 中文内容. ${"wrapped content ".repeat(10)}\n\n\`\`\`ts\nconst value = 42;\n\`\`\``;
	const components = [user(text), assistant(message([{ type: "text", text }]))];
	for (const width of [87, 30]) {
		for (const component of components) {
			const lines = component.render(width).map(stripTerminalSequences);
			expect(lines.every((line) => visibleWidth(line) <= width)).toBe(true);
			expect(lines.every((line) => line.startsWith("▌"))).toBe(true);
			expect(lines.join("").replace(/[^\p{Script=Han}]/gu, "")).toBe("中文内容");
			expect(lines.join("\n")).toContain("const value = 42;");
		}
	}
});

test("keeps sender bars and shell integration markers while streaming and after completion", () => {
	const reply = assistant();
	for (const streaming of [true, false]) {
		reply.updateContent(message([{ type: "text", text: "I will inspect login." }]), streaming);
		const lines = reply.render(87);
		expect(
			lines
				.map(stripTerminalSequences)
				.find((line) => line.includes("I will"))
				?.trimEnd(),
		).toBe("▌ I will inspect login.");
		expect(lines[0]).toContain("\x1b]133;A\x07");
		expect(lines[lines.length - 1]).toContain("\x1b]133;B\x07\x1b]133;C\x07");
	}
	const lines = user("Check login.").render(87);
	expect(lines[0]).toContain("\x1b]133;A\x07");
	expect(lines[lines.length - 1]).toContain("\x1b]133;B\x07\x1b]133;C\x07");
});

test("keeps thinking clickable after adding the sender bar", () => {
	const reply = assistant(
		message([
			{ type: "thinking", thinking: "Inspect credentials." },
			{ type: "text", text: "I will check login." },
		]),
	);
	const width = 50;
	const lines = reply.render(width).map(stripTerminalSequences);
	const y = lines.findIndex((line) => line.includes("Inspect credentials."));
	const event: TuiMouseEvent = {
		type: "click",
		button: "left",
		x: 2,
		y,
		screenX: 2,
		screenY: y,
		width,
		height: lines.length,
		shift: false,
		alt: false,
		ctrl: false,
		clickCount: 1,
	};
	expect(reply.handleMouse({ ...event, x: 0 })).toBeUndefined();
	expect(reply.handleMouse(event)?.handled).toBe(true);
	const collapsed = reply.render(width).map(stripTerminalSequences).join("\n");
	expect(collapsed).not.toContain("Inspect credentials.");
	expect(collapsed).toContain("▌ Thinking...");
	expect(collapsed).toContain("▌ I will check login.");
});

test("colors every row of a block through formatted text, code, and thinking", async () => {
	setCapabilities({ images: null, trueColor: true, hyperlinks: false });
	initTheme("dark", false);
	const text = "**Check** `login`.\n\n```ts\nconst value = 42;\n```";
	const components = [
		user(text),
		assistant(
			message([
				{ type: "thinking", thinking: "Inspect credentials." },
				{ type: "text", text },
			]),
		),
	];
	for (const component of components) {
		const lines = component.render(50);
		const terminal = await renderTerminal(lines, 50);
		try {
			for (const [row, line] of lines.entries()) {
				expect(stripTerminalSequences(line).startsWith("▌")).toBe(true);
				const rendered = terminal.buffer.active.getLine(row)!;
				const background = rendered.getCell(0)!.getBgColor();
				expect(rendered.getCell(0)!.isBgRGB()).toBe(true);
				for (let column = 1; column < 50; column++) {
					expect(rendered.getCell(column)!.getBgColor()).toBe(background);
				}
			}
			expect(component.render(50)).toEqual(lines);
		} finally {
			terminal.dispose();
		}
	}
});

test("keeps tool rows inside the assistant block while leaving their own shade visible", async () => {
	setCapabilities({ images: null, trueColor: true, hyperlinks: false });
	initTheme("dark", false);
	const reply = assistant(
		message(
			[
				{ type: "text", text: "Reading authentication." },
				{ type: "toolCall", id: "codemode-1", name: "codemode", arguments: { code: "return 42" } },
			],
			"toolUse",
		),
	);
	const tool = new ToolExecutionComponent(
		"codemode",
		"codemode-1",
		{ code: "return 42" },
		{ outputPad: 1 },
		undefined,
		fakeTui(),
		process.cwd(),
	);
	reply.addTool(tool);
	const lines = reply.render(60);
	const toolRow = lines.findIndex((line) => stripTerminalSequences(line).includes("codemode"));
	expect(toolRow).toBeGreaterThan(lines.findIndex((line) => line.includes("Reading")));
	expect(lines.map(stripTerminalSequences).every((line) => line.startsWith("▌"))).toBe(true);

	const terminal = await renderTerminal(lines, 60);
	try {
		const buffer = terminal.buffer.active;
		const blockRow = lines.findIndex((line) => line.includes("Reading"));
		const blockBackground = buffer.getLine(blockRow)!.getCell(1)!.getBgColor();
		expect(buffer.getLine(toolRow)!.getCell(1)!.getBgColor()).not.toBe(blockBackground);
		expect(buffer.getLine(toolRow)!.getCell(1)!.isBgRGB()).toBe(true);
		for (const row of [blockRow, toolRow]) {
			expect(buffer.getLine(row)!.getCell(0)!.getBgColor()).toBe(blockBackground);
		}
	} finally {
		terminal.dispose();
	}
});

test("keeps one continuous bar across assistant messages and tool rows in a turn", async () => {
	setCapabilities({ images: null, trueColor: true, hyperlinks: false });
	initTheme("dark", false);
	const reply = assistant();
	reply.updateContent(message([{ type: "text", text: "First." }]), false);
	reply.addTool(
		new ToolExecutionComponent(
			"bash",
			"bash-1",
			{ command: "exit 3" },
			{ outputPad: 1 },
			undefined,
			fakeTui(),
			process.cwd(),
		),
	);
	reply.startSection();
	reply.updateContent(message([{ type: "text", text: "Second." }]), false);

	const lines = reply.render(60);
	const plain = lines.map(stripTerminalSequences);
	expect(plain.every((line) => line.startsWith("▌"))).toBe(true);
	expect(plain.join("\n").indexOf("First.")).toBeLessThan(plain.join("\n").indexOf("bash"));
	expect(plain.join("\n").indexOf("bash")).toBeLessThan(plain.join("\n").indexOf("Second."));

	const terminal = await renderTerminal(lines, 60);
	try {
		const buffer = terminal.buffer.active;
		for (let row = 0; row < lines.length; row++) {
			const cell = buffer.getLine(row)!.getCell(0)!;
			expect(cell.isBgRGB()).toBe(true);
			expect(cell.getFgColor()).toBe(buffer.getLine(0)!.getCell(0)!.getFgColor());
		}
	} finally {
		terminal.dispose();
	}
});

test("does not add a bar or spacing for an empty or hidden assistant message", () => {
	expect(assistant(message([])).render(50)).toEqual([]);
	expect(assistant(message([{ type: "thinking", thinking: "Inspect credentials." }]), true, "").render(50)).toEqual(
		[],
	);
});

test("marks errors and tool preambles without adding shell integration zones to tool messages", () => {
	const failed = assistant({ ...message([], "error"), errorMessage: "Missing credentials" });
	expect(failed.render(50).map(stripTerminalSequences).join("\n")).toContain("▌ Error: Missing credentials");
	const tool = assistant(
		message(
			[
				{ type: "text", text: "Reading authentication." },
				{ type: "toolCall", id: "read-1", name: "read", arguments: { path: "auth.ts" } },
			],
			"toolUse",
		),
	);
	const lines = tool.render(50);
	expect(lines.map(stripTerminalSequences).join("\n")).toContain("▌ Reading authentication.");
	expect(lines.join("\n")).not.toContain("\x1b]133;");
});
