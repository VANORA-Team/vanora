import { Box, type Component, Markdown, Text, VirtualStack } from "vanora/tui";
import { describe, expect, test } from "vitest";
import { renderLayoutFrame } from "../../tui/src/layout.ts";
import { createChatViewport } from "../src/modes/interactive/chat-viewport.ts";
import { MessageBlock } from "../src/modes/interactive/components/message-block.ts";
import { TranscriptHost } from "../src/modes/interactive/components/transcript-host.ts";
import { getMarkdownTheme, initTheme } from "../src/modes/interactive/theme/theme.ts";

function selectableTranscript(content: Component, width: number) {
	const message = new MessageBlock("assistant");
	message.addChild(content);
	const document = new VirtualStack();
	document.addChild(message);
	const copied: string[] = [];
	const viewport = createChatViewport({
		document: new TranscriptHost(document),
		pendingMessages: new Text(),
		status: new Text(),
		editor: new Text(),
		footer: new Text(),
		scrollbar: "hidden",
		copyOnSelect: () => false,
		copySelection: async (text) => {
			copied.push(text);
			return true;
		},
	});
	renderLayoutFrame(viewport.root, width, 40, () => {});
	return { pane: viewport.transcript, rows: document.measureLines(width - 2), copied };
}

const python =
	'print("Hello, " + input("请输入你的名字：") + "！今天是 " + __import__("datetime").datetime.now().strftime("%Y-%m-%d %H:%M:%S"))';

describe("transcript copy whitespace", () => {
	test.each([42, 72, 110])("copies a wrapped Python block without layout padding at width %i", async (width) => {
		initTheme("dark");
		const source = `\`\`\`python\n${python}\n\`\`\``;
		const { pane, rows, copied } = selectableTranscript(new Markdown(source, 1, 0, getMarkdownTheme()), width);
		expect(rows).toBeGreaterThan(3);
		pane.selection.press({ x: 0, y: 0 });
		pane.selection.drag({ x: width - 1, y: rows - 1 });
		pane.selection.release({ x: width - 1, y: rows - 1 });
		expect(pane.getSelectedText()).toBe(`\`\`\`python\n  ${python}\n\`\`\``);
		expect(await pane.copySelectedText()).toBe(true);
		expect(copied).toEqual([`\`\`\`python\n  ${python}\n\`\`\``]);
	});

	test("preserves spaces dropped at word wraps without adding row padding", () => {
		initTheme("dark");
		const source = "one two   three four five six seven eight nine ten";
		const { pane, rows } = selectableTranscript(new Text(source, 1, 0), 22);
		pane.selection.press({ x: 0, y: 0 });
		pane.selection.drag({ x: 21, y: rows - 1 });
		pane.selection.release({ x: 21, y: rows - 1 });
		expect(pane.getSelectedText()).toBe(source);
	});

	test("copies a wrapped streaming code block without padding or added token spaces", () => {
		initTheme("dark");
		const source = `\`\`\`python\n${python}\n\`\`\``;
		const { pane, rows } = selectableTranscript(new Text(source, 1, 0), 72);
		pane.selection.press({ x: 0, y: 0 });
		pane.selection.drag({ x: 71, y: rows - 1 });
		pane.selection.release({ x: 71, y: rows - 1 });
		expect(pane.getSelectedText()).toBe(source);
	});

	test("propagates content bounds through a padded box", () => {
		initTheme("dark");
		const box = new Box(3, 0);
		const source = "hello world and another long line";
		box.addChild(new Text(source, 2, 0));
		const { pane, rows } = selectableTranscript(box, 24);
		// Select the full range in reverse to exercise both endpoint orderings.
		pane.selection.press({ x: 23, y: rows - 1 });
		pane.selection.drag({ x: 0, y: 0 });
		pane.selection.release({ x: 0, y: 0 });
		expect(pane.getSelectedText()).toBe(source);
	});

	test("keeps real code indentation and newlines when copying part of a block", () => {
		initTheme("dark");
		const code = 'if ready:\n    print("a  b")';
		const { pane, rows } = selectableTranscript(
			new Markdown(`\`\`\`python\n${code}\n\`\`\``, 1, 0, getMarkdownTheme()),
			80,
		);
		pane.selection.press({ x: 4, y: 1 });
		pane.selection.drag({ x: 79, y: rows - 2 });
		pane.selection.release({ x: 79, y: rows - 2 });
		expect(pane.getSelectedText()).toBe('if ready:\n      print("a  b")');
	});

	test("copies a partial selection across soft wraps using the visible endpoints", () => {
		initTheme("dark");
		const source = "abcdefghijklmnopqrstuvwxyz0123456789";
		const { pane, rows } = selectableTranscript(new Text(source, 1, 0), 20);
		expect(rows).toBe(3);
		// The message bar and output padding occupy two cells; each row holds 15 letters.
		pane.selection.press({ x: 5, y: 0 });
		pane.selection.drag({ x: 6, y: 1 });
		pane.selection.release({ x: 6, y: 1 });
		expect(pane.getSelectedText()).toBe(source.slice(3, 20));
	});
});
